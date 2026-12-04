//! The desktop side: one long-lived rtx-control process speaking JSON lines
//! (crates/control/src/control.rs). The session
//! starts on first use and stops after IDLE_STOP_MS without requests, which also removes GNOME's
//! screen-sharing indicator. Lines without an id are events (peer_state, peer_message).
//!
//! A helper that exits (it crashed, or its screen capture stalled for good: see
//! CONTROL_EXIT_CAPTURE_STALLED) fails the requests it had not answered, and the next request
//! starts a new one.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, oneshot};

use crate::error::ApiError;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const REDETECT_INTERVAL: Duration = Duration::from_secs(30);
/// How often the service checks which session has the console.
const CONSOLE_CHECK: Duration = Duration::from_secs(1);
const IDLE_STOP: Duration = Duration::from_secs(5 * 60);
/// "Someone is using this computer" (#2670): an open live view, or real use this recently.
const IN_USE_WINDOW: Duration = Duration::from_secs(60);
/// A live view's own bookkeeping; not use by itself. `displays` is asked every few seconds while
/// a live view is open (realtimex-link#12).
const BOOKKEEPING_OPS: [&str; 3] = ["peer_close", "peer_send", "displays"];
/// The JSON-lines protocol this daemon speaks with rtx-control.
pub const CONTROL_PROTOCOL: u64 = 2;
/// rtx-control's code for a request naming a display that isn't attached (realtimex-link#12).
pub const DISPLAY_NOT_FOUND: &str = "display-not-found";
/// rtx-control's codes for the window ops (realtimex-ai-app#3055): a window id that isn't open
/// (now), an op this desktop doesn't have (windows on Wayland), a locked screen.
pub const WINDOW_NOT_FOUND: &str = "window-not-found";
pub const UNSUPPORTED: &str = "unsupported";
pub const SCREEN_LOCKED: &str = "screen-locked";
/// How many virtual displays a headless GNOME Wayland session may record (the `virtualDisplays`
/// setting, realtimex-link#12), and how many by default: one, as since 0.2.6.
pub const VIRTUAL_DISPLAYS: std::ops::RangeInclusive<u64> = 1..=4;
pub const DEFAULT_VIRTUAL_DISPLAYS: u32 = 1;
/// rtx-control's exit code when a ScreenCaptureKit request it gave up on never answered, which
/// leaves its screenshots and live view refused until it ends (crates/control/src/main.rs,
/// EXIT_CAPTURE_STALLED). Nothing to do but start a new one, which the next request does.
const CONTROL_EXIT_CAPTURE_STALLED: i32 = 75;
/// How long an exited helper (its stdout closed) may take to be reaped before it is killed.
const EXIT_REAP: Duration = Duration::from_secs(2);
/// The codes of a request the helper didn't answer in time, and of one failed because its helper
/// was ended for not working (realtimex-link#17): the computer is there, its screen didn't start.
pub const HELPER_TIMEOUT: &str = "helper-timeout";
pub const HELPER_RESTARTED: &str = "helper-restarted";

/// A request failed because the helper didn't answer or was ended: asking it again now waits
/// for the same helper again.
pub fn helper_failed(error: &ApiError) -> bool {
    matches!(
        error.code.as_deref(),
        Some(HELPER_TIMEOUT) | Some(HELPER_RESTARTED)
    )
}

/// realtimex-link#17: when a running helper counts as wedged. On usa-dgx-01 one kept answering
/// screenshots while every live view stayed on "Connecting…", so the check covers the views too.
/// Every rule ends the helper (SIGTERM, then SIGKILL after EXIT_REAP); the next request starts a
/// new one.
#[derive(Clone, Debug)]
pub struct HealthLimits {
    /// How often `health` is asked while a helper runs.
    pub interval: Duration,
    /// How long one `health` may take before it counts as missed.
    pub timeout: Duration,
    /// Missed `health` checks in a row that end it (`unresponsive`).
    pub misses: u32,
    /// A `peer_offer` unanswered this long ends it (`offer-timeout`).
    pub offer: Duration,
    /// Any other request (`start`, `displays`, …) unanswered this long fails `helper-timeout`.
    pub request: Duration,
    /// A live view neither connected nor closed this long after its offer (`view-not-connected`).
    pub connect: Duration,
    /// A connected live view whose frame request went unanswered this long (`view-no-frames`).
    pub frames: Duration,
    /// Live-view captures failing for an unknown reason this long, across views, and still
    /// failing (`capture-failing`): shorter than the viewer's own 20 s, which closes its view.
    pub capture: Duration,
}

impl Default for HealthLimits {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(10),
            timeout: Duration::from_secs(5),
            misses: 2,
            offer: REQUEST_TIMEOUT,
            request: REQUEST_TIMEOUT,
            // The helper's own CONNECT_TIMEOUT (30 s) and 15 s more.
            connect: Duration::from_secs(45),
            frames: Duration::from_secs(20),
            capture: Duration::from_secs(15),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Detected {
    pub binary: Option<PathBuf>,
    pub reason: Option<String>,
    pub code: Option<String>,
}

/// Ask a binary whether it is an rtx-control this daemon can drive (`--check`).
fn check_control_binary(binary: &Path) -> Result<(), String> {
    let output = crate::util::command(binary)
        .arg("--check")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|_| "it did not answer its check".to_string())?;
    let first = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    let report: Value = serde_json::from_str(&first).unwrap_or(Value::Null);
    if report.get("code").and_then(Value::as_str) == Some("control-moved") {
        return Err("it is rtx-capture, which no longer contains Remote Control".into());
    }
    if report.get("tool").and_then(Value::as_str) != Some("rtx-control") {
        return Err("it did not identify itself as rtx-control".into());
    }
    if report.get("protocol").and_then(Value::as_u64) != Some(CONTROL_PROTOCOL) {
        let theirs = report
            .get("protocol")
            .map_or("unknown".into(), Value::to_string);
        return Err(format!(
            "it is from another release (protocol {theirs}; this daemon needs {CONTROL_PROTOCOL})"
        ));
    }
    if report.get("input") != Some(&Value::Bool(true)) {
        return Err("it has no mouse and keyboard input on this desktop".into());
    }
    if !output.status.success() {
        return Err(format!("its check failed (exit {})", output.status));
    }
    Ok(())
}

/// This daemon's own rtx-control: RTX_REMOTE_CONTROL_BIN when set (empty: none), else the one
/// installed next to rtx-linkd.
fn resolve_binary() -> Detected {
    let name = if cfg!(windows) {
        "rtx-control.exe"
    } else {
        "rtx-control"
    };
    let named = std::env::var_os("RTX_REMOTE_CONTROL_BIN");
    let candidates: Vec<PathBuf> = match &named {
        Some(path) if path.is_empty() => vec![],
        Some(path) => vec![PathBuf::from(path)],
        None => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
            .into_iter()
            .collect(),
    };
    let found: Vec<PathBuf> = candidates
        .into_iter()
        .filter(|path| path.is_file())
        .collect();
    if found.is_empty() {
        return Detected {
            binary: None,
            code: Some("control-missing".into()),
            reason: Some(
                "Remote Control needs rtx-control, which is not installed next to rtx-linkd".into(),
            ),
        };
    }
    let mut problem = None;
    for candidate in found {
        match check_control_binary(&candidate) {
            Ok(()) => {
                return Detected {
                    binary: Some(candidate),
                    reason: None,
                    code: None,
                }
            }
            Err(reason) => problem = problem.or(Some(reason)),
        }
    }
    Detected {
        binary: None,
        code: Some("control-incompatible".into()),
        reason: Some(format!(
            "Remote Control can't use the rtx-control it found: {}",
            problem.unwrap_or_default()
        )),
    }
}

fn has_gstreamer_pipewire() -> bool {
    crate::util::command("gst-inspect-1.0")
        .arg("pipewiresrc")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Which helper can drive this desktop, or the reason (and a `code` the UI can act on).
pub fn detect() -> Detected {
    let none = |reason: &str, code: Option<&str>| Detected {
        binary: None,
        reason: Some(reason.into()),
        code: code.map(Into::into),
    };
    if cfg!(target_os = "linux") {
        let var = session_var;
        let session = var("XDG_SESSION_TYPE").to_lowercase();
        let desktop = var("XDG_CURRENT_DESKTOP").to_lowercase();
        let wayland = session == "wayland" || !var("WAYLAND_DISPLAY").is_empty();
        if !wayland && var("DISPLAY").is_empty() {
            return none(
                "Remote Control needs a desktop session on Linux (X11, or GNOME on Wayland)",
                None,
            );
        }
        if wayland && !desktop.contains("gnome") {
            return none("Remote Control on Wayland needs GNOME; other Wayland desktops are not supported yet", None);
        }
        if wayland && !has_gstreamer_pipewire() {
            return none(
                "Remote Control on Linux needs GStreamer with its PipeWire plugin (gstreamer1.0-tools, gstreamer1.0-pipewire)",
                Some("gstreamer-missing"),
            );
        }
    }
    if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
        return resolve_binary();
    }
    none(
        &format!(
            "Remote Control is not available on {} yet",
            std::env::consts::OS
        ),
        None,
    )
}

/// Variables of the desktop session this daemon serves: its own, else the session's (a daemon
/// started outside the desktop, from a terminal or a service, may lack them).
const SESSION_VARS: [&str; 6] = [
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// This user's desktop session environment (Linux): the environment of its desktop shell, found
/// in /proc. Empty when there is none (no one signed in to the desktop yet).
#[cfg(target_os = "linux")]
fn desktop_session_env() -> std::collections::HashMap<String, String> {
    use std::os::unix::fs::MetadataExt;
    const SHELLS: [&str; 5] = [
        "gnome-shell",
        "plasmashell",
        "kwin_wayland",
        "xfce4-session",
        "cinnamon",
    ];
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let dir = entry.path();
        let shell = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
        if !SHELLS.contains(&shell.trim()) || entry.metadata().map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let Ok(raw) = std::fs::read(dir.join("environ")) else {
            continue;
        };
        return raw
            .split(|byte| *byte == 0)
            .filter_map(|pair| {
                let pair = String::from_utf8_lossy(pair);
                pair.split_once('=')
                    .map(|(name, value)| (name.to_string(), value.to_string()))
            })
            .collect();
    }
    Default::default()
}

#[cfg(not(target_os = "linux"))]
fn desktop_session_env() -> std::collections::HashMap<String, String> {
    Default::default()
}

/// A session variable: this daemon's own, else the desktop session's.
fn session_var(name: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| desktop_session_env().remove(name))
        .unwrap_or_default()
}

/// Desktop session variables a daemon started outside the desktop may lack.
fn helper_env(command: &mut Command) {
    let session = desktop_session_env();
    for name in SESSION_VARS {
        if std::env::var_os(name).is_none_or(|value| value.is_empty()) {
            if let Some(value) = session.get(name) {
                command.env(name, value);
            }
        }
    }
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let runtime =
            std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{uid}"));
        command.env("XDG_RUNTIME_DIR", &runtime);
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
            && !session.contains_key("DBUS_SESSION_BUS_ADDRESS")
        {
            command.env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={runtime}/bus"),
            );
        }
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// A failed helper answer: 409 with its `code` when the desktop refused the input, 404 for a
/// display (realtimex-link#12) or window that isn't there, 501 for what this desktop can't do,
/// 423 for a locked screen (realtimex-ai-app#3055), else 502.
fn helper_error(message: &Value, fallback: &str) -> ApiError {
    let text = message
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or(fallback);
    match message.get("code").and_then(Value::as_str) {
        Some(code) => {
            let mut error = ApiError::coded(helper_status(code), code, text);
            // The helper's own wait (the accessibility runner's breaker, ax.rs).
            error.retry_after_ms = message.get("retryAfterMs").and_then(Value::as_u64);
            error
        }
        None => ApiError::new(502, text),
    }
}

/// The HTTP status of an rtx-control failure code.
fn helper_status(code: &str) -> u16 {
    match code {
        DISPLAY_NOT_FOUND | WINDOW_NOT_FOUND => 404,
        UNSUPPORTED => 501,
        SCREEN_LOCKED => 423,
        // The accessibility runner's (ax.rs).
        "bad-request" => 400,
        "busy" | "unavailable" => 503,
        "timeout" => 504,
        _ => 409,
    }
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, ApiError>>>;

struct Running {
    child: crate::helper::Child,
    generation: u64,
    spawned: Spawned,
}

/// What the helper was when it started, to compare with when it is ended (realtimex-link#17:
/// "was its binary replaced under it?").
struct Spawned {
    at: Instant,
    pid: Option<u32>,
    binary: PathBuf,
    file: Option<FileStamp>,
}

#[derive(Clone, Copy, PartialEq)]
struct FileStamp {
    size: u64,
    modified: Option<u64>,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            size: meta.len(),
            modified: meta
                .modified()
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|since| since.as_secs()),
        })
    }

    fn describe(stamp: Option<Self>) -> String {
        match stamp {
            Some(Self { size, modified }) => format!(
                "size={size} mtime={}",
                modified.map_or("?".to_string(), |at| at.to_string())
            ),
            None => "missing".to_string(),
        }
    }
}

#[derive(Default)]
struct Inner {
    running: Option<Running>,
    started: bool,
    open_peers: HashSet<u64>,
    last_use: Option<Instant>,
    last_stderr: Option<String>,
    idle_deadline: Option<Instant>,
    last_permissions_granted: Option<bool>,
    /// `health` checks missed in a row by the running helper.
    missed: u32,
    /// Helpers ended because they stopped working, and the last one: (when, why).
    restarts: u64,
    last_restart: Option<(String, String)>,
    /// Helpers being ended (realtimex-link#17 QA), each true once its process is gone. Set in the
    /// same step that takes `running`, and kept until gone: a new helper starts only after them.
    /// A stopped helper still holds its desktop session (GNOME's screen cast), and a helper
    /// started next to it gets "Unknown stream" for every frame.
    retiring: Vec<tokio::sync::watch::Receiver<bool>>,
}

pub struct Backend {
    inner: Mutex<Inner>,
    detected: Mutex<(Detected, Instant)>,
    pending: Arc<Mutex<Pending>>,
    next_id: AtomicU64,
    generation: AtomicU64,
    events: broadcast::Sender<Value>,
    start_lock: tokio::sync::Mutex<()>,
    /// The running helper's stdin (generation, pipe); one writer at a time.
    stdin: tokio::sync::Mutex<Option<(u64, crate::helper::Writer)>>,
    /// Virtual displays a headless GNOME Wayland session records, told to each new session.
    virtual_displays: std::sync::atomic::AtomicU32,
    health: Mutex<HealthLimits>,
    /// Tests: end_wedged waits here (reached, then released) after taking `running`.
    #[cfg(test)]
    retire_pause: Mutex<Option<Arc<(std::sync::Barrier, std::sync::Barrier)>>>,
}

impl Backend {
    pub fn new() -> Arc<Self> {
        Self::with_detected(detect())
    }

    pub fn with_detected(detected: Detected) -> Arc<Self> {
        let (events, _) = broadcast::channel(1024);
        let backend = Arc::new(Self {
            inner: Mutex::new(Inner::default()),
            detected: Mutex::new((detected, Instant::now())),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(1),
            generation: AtomicU64::new(0),
            events,
            start_lock: tokio::sync::Mutex::new(()),
            stdin: tokio::sync::Mutex::new(None),
            virtual_displays: std::sync::atomic::AtomicU32::new(DEFAULT_VIRTUAL_DISPLAYS),
            health: Mutex::new(HealthLimits::default()),
            #[cfg(test)]
            retire_pause: Mutex::new(None),
        });
        Self::spawn_idle_watch(&backend);
        backend
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn limits(&self) -> HealthLimits {
        self.health.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    #[cfg(test)]
    pub fn set_health_limits(&self, limits: HealthLimits) {
        *self.health.lock().unwrap_or_else(|p| p.into_inner()) = limits;
    }

    /// Stop the session after IDLE_STOP without requests, unless a live view is open.
    fn spawn_idle_watch(backend: &Arc<Self>) {
        let weak = Arc::downgrade(backend);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let Some(backend) = weak.upgrade() else {
                    return;
                };
                let due = {
                    let mut inner = backend.inner();
                    match inner.idle_deadline {
                        Some(deadline) if Instant::now() >= deadline => {
                            if inner.open_peers.is_empty() {
                                inner.idle_deadline = None;
                                true
                            } else {
                                inner.idle_deadline = Some(Instant::now() + IDLE_STOP);
                                false
                            }
                        }
                        _ => false,
                    }
                };
                if due {
                    let _ = backend.stop().await;
                }
            }
        });
    }

    /// The `virtualDisplays` setting, for the next session's `start`.
    pub fn set_virtual_displays(&self, count: u32) {
        self.virtual_displays.store(count, Ordering::SeqCst);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    fn emit(&self, event: Value) {
        // Ctrl+Alt+Delete from a viewer (realtimex-link#10): only the daemon can send it.
        if event.get("event").and_then(Value::as_str) == Some("secure_attention") {
            crate::secure_attention::send();
            return;
        }
        if event.get("event").and_then(Value::as_str) == Some("peer_state") {
            if let Some(session) = event.get("session").and_then(Value::as_u64) {
                logln!(
                    "[remote-control] live view {session}: {}",
                    event.get("state").and_then(Value::as_str).unwrap_or("?")
                );
                let mut inner = self.inner();
                if event.get("state").and_then(Value::as_str) == Some("closed") {
                    inner.open_peers.remove(&session);
                } else {
                    inner.open_peers.insert(session);
                }
            }
        }
        let _ = self.events.send(event);
    }

    /// Detection is retried while unavailable, e.g. when rtx-control is installed after start.
    pub fn detected(&self) -> Detected {
        let mut detected = self.detected.lock().unwrap_or_else(|p| p.into_inner());
        if detected.0.binary.is_none() && detected.1.elapsed() >= REDETECT_INTERVAL {
            *detected = (detect(), Instant::now());
        }
        detected.0.clone()
    }

    pub fn available(&self) -> bool {
        self.detected().binary.is_some()
    }

    pub fn started(&self) -> bool {
        self.inner().started
    }

    /// True while a live view is open or the computer was used in the last minute.
    pub fn in_use(&self) -> bool {
        let inner = self.inner();
        inner.started
            && (!inner.open_peers.is_empty()
                || inner
                    .last_use
                    .is_some_and(|at| at.elapsed() < IN_USE_WINDOW))
    }

    fn spawn_helper(binary: &Path) -> Result<Child, ApiError> {
        let mut command = crate::util::tokio_command(binary);
        helper_env(&mut command);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command.spawn().map_err(|error| {
            ApiError::new(502, format!("Remote Control helper did not start: {error}"))
        })
    }

    async fn ensure_child(self: &Arc<Self>) -> Result<(), ApiError> {
        let mut stdin_slot = self.stdin.lock().await;
        if self.inner().running.is_some() && stdin_slot.is_some() {
            return Ok(());
        }
        let detected = self.detected();
        let Some(binary) = detected.binary else {
            return Err(ApiError::coded(
                501,
                "unavailable",
                detected.reason.unwrap_or_default(),
            ));
        };
        // Wait (bounded: their reaper SIGKILLs at EXIT_REAP) for helpers being ended to be gone.
        // The fences stay in `inner` until then, so a waiter that is cancelled leaves them for
        // the next one.
        let fences: Vec<_> = {
            let mut inner = self.inner();
            inner
                .retiring
                .retain(|fence| !*fence.borrow() && fence.has_changed().is_ok());
            inner.retiring.clone()
        };
        for mut fence in fences {
            let _ = tokio::time::timeout(EXIT_REAP * 3, fence.wait_for(|gone| *gone)).await;
        }
        let file = FileStamp::of(&binary);
        let spawned = crate::helper::spawn(&binary, || {
            Self::spawn_helper(&binary).map_err(|error| std::io::Error::other(error.message))
        })
        .await
        .map_err(helper_did_not_start)?;
        let crate::helper::Spawned {
            child,
            stdin,
            stdout,
            stderr,
            session,
        } = spawned;
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(session) = session {
            self.follow_console(generation, session);
        }
        // The last stderr line in a kill's diagnostics is this helper's, never an earlier one's.
        self.inner().last_stderr = None;
        if let Some(stderr) = stderr {
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let line = line.trim().to_string();
                    if line.is_empty() {
                        continue;
                    }
                    logln!("[remote-control] helper: {line}");
                    if let Some(backend) = weak.upgrade() {
                        if backend.generation.load(Ordering::SeqCst) == generation {
                            backend.inner().last_stderr = Some(line.chars().take(300).collect());
                        }
                    }
                }
            });
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Some(backend) = weak.upgrade() else {
                    return;
                };
                backend.on_line(&line);
            }
            if let Some(backend) = weak.upgrade() {
                backend.on_exit(generation);
            }
        });
        let pid = child.pid();
        logln!(
            "[remote-control] helper started: pid={} binary={} {}",
            pid.map_or("?".to_string(), |pid| pid.to_string()),
            binary.display(),
            FileStamp::describe(file),
        );
        {
            let mut inner = self.inner();
            inner.missed = 0;
            inner.running = Some(Running {
                child,
                generation,
                spawned: Spawned {
                    at: Instant::now(),
                    pid,
                    binary: binary.clone(),
                    file,
                },
            });
        }
        *stdin_slot = Some((generation, stdin));
        self.watch_health(generation);
        Ok(())
    }

    /// The running helper's generation, if one runs.
    fn generation_running(&self) -> Option<u64> {
        self.inner().running.as_ref().map(|r| r.generation)
    }

    /// Ask the helper `generation` for `health` every interval while it runs (realtimex-link#17),
    /// and end it when one of HealthLimits' rules says it is wedged. The checks never start a
    /// helper or a session and never count as use: an idle session still stops after IDLE_STOP.
    fn watch_health(self: &Arc<Self>, generation: u64) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(limits) = weak.upgrade().map(|backend| backend.limits()) else {
                    return;
                };
                tokio::time::sleep(limits.interval).await;
                let Some(backend) = weak.upgrade() else { return };
                if backend.generation_running() != Some(generation) {
                    return;
                }
                let asked = backend
                    .send_line(Some(generation), "health", &json!({}), limits.timeout)
                    .await;
                match asked {
                    Err(error) if error.status == 504 => {
                        let missed = {
                            let mut inner = backend.inner();
                            inner.missed += 1;
                            inner.missed
                        };
                        logln!("[remote-control] helper didn't answer its health check ({missed} in a row)");
                        if missed >= limits.misses {
                            backend.end_wedged(generation, "unresponsive");
                            return;
                        }
                    }
                    // Gone: on_exit has it.
                    Err(error) if error.status == 502 && error.message.contains("exited") => return,
                    // Any other answer is an answer: an older helper says `unknown op`.
                    other => {
                        backend.inner().missed = 0;
                        if let Some(reason) = other.ok().and_then(|reply| view_problem(&reply, &limits)) {
                            backend.end_wedged(generation, &reason);
                            return;
                        }
                    }
                }
            }
        });
    }

    /// End the helper `generation` because it stopped working (realtimex-link#17): say why, with
    /// what it looked like, fail its requests and close its live views at once (each viewer
    /// sees its view end and can start another, which starts a new helper).
    fn end_wedged(&self, generation: u64, reason: &str) {
        let (gone, running, peers, last_stderr) = {
            let mut inner = self.inner();
            if inner.running.as_ref().map(|r| r.generation) != Some(generation) {
                return;
            }
            inner.started = false;
            inner.idle_deadline = None;
            inner.missed = 0;
            inner.restarts += 1;
            inner.last_restart = Some((crate::util::iso_now(), reason.to_string()));
            // The fence is up in the same step that takes `running`: no replacement can start
            // between the two.
            let (gone, fence) = tokio::sync::watch::channel(false);
            inner.retiring.push(fence);
            (
                gone,
                inner.running.take(),
                inner.open_peers.drain().collect::<Vec<_>>(),
                inner.last_stderr.clone(),
            )
        };
        let Some(mut running) = running else { return };
        #[cfg(test)]
        if let Some(pause) = self
            .retire_pause
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            pause.0.wait();
            pause.1.wait();
        }
        logln!(
            "[remote-control] ending the helper: {reason}; {}",
            diagnostics(&running.spawned, last_stderr.as_deref())
        );
        let message = format!("Remote Control helper stopped working ({reason}) and was ended");
        for (_, reply) in self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
        {
            // Its own code: RealTimeX tells "the screen didn't start" from "offline" by it.
            let _ = reply.send(Err(ApiError::coded(502, HELPER_RESTARTED, message.clone())));
        }
        for session in peers {
            self.emit(json!({ "event": "peer_state", "session": session, "state": "closed" }));
        }
        running.child.terminate();
        tokio::spawn(async move {
            if tokio::time::timeout(EXIT_REAP, running.child.wait()).await.is_err() {
                running.child.start_kill();
                let _ = running.child.wait().await;
            }
            let _ = gone.send(true);
        });
    }

    /// The `helper` object of the status answers (realtimex-link#17): whether it runs, answers,
    /// and how often it was ended for not working.
    pub fn helper_state(&self) -> Value {
        let inner = self.inner();
        let state = match &inner.running {
            None => "stopped",
            Some(_) if inner.missed > 0 => "unresponsive",
            Some(_) => "running",
        };
        json!({
            "state": state,
            "pid": inner.running.as_ref().and_then(|r| r.spawned.pid),
            "restarts": inner.restarts,
            "lastRestart": inner.last_restart.as_ref().map(|(at, reason)| json!({ "at": at, "reason": reason })),
        })
    }

    fn on_line(&self, line: &str) {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if message.get("event").is_some() {
            self.emit(message);
            return;
        }
        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            return;
        };
        let Some(reply) = self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id)
        else {
            return;
        };
        let result = if message.get("ok") == Some(&Value::Bool(true)) {
            Ok(message)
        } else {
            Err(helper_error(&message, "Remote Control failed"))
        };
        let _ = reply.send(result);
    }

    /// The helper's stdout closed: it is gone. Its unanswered requests fail; with `running`
    /// empty, the next request starts a new helper.
    fn on_exit(&self, generation: u64) {
        let (exited, peers): (Option<Running>, Vec<u64>) = {
            let mut inner = self.inner();
            if inner.running.as_ref().map(|r| r.generation) != Some(generation) {
                return;
            }
            let exited = inner.running.take();
            inner.started = false;
            inner.idle_deadline = None;
            (exited, inner.open_peers.iter().copied().collect())
        };
        if let Some(exited) = exited {
            tokio::spawn(report_exit(exited.child));
        }
        let stderr = self.inner().last_stderr.clone();
        let message = format!(
            "Remote Control helper exited{}",
            stderr.map(|s| format!(": {s}")).unwrap_or_default()
        );
        for (_, reply) in self
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
        {
            let _ = reply.send(Err(ApiError::new(502, message.clone())));
        }
        // The helper took its peer sessions with it.
        for session in peers {
            self.emit(json!({ "event": "peer_state", "session": session, "state": "closed" }));
        }
    }

    async fn send(self: &Arc<Self>, op: &str, params: &Value) -> Result<Value, ApiError> {
        let limits = self.limits();
        let timeout = if op == "peer_offer" {
            limits.offer
        } else {
            limits.request
        };
        self.send_within(op, params, timeout).await
    }

    /// One op of the long-lived helper without starting a capture or input session (the
    /// accessibility layer and the window list need none: no GNOME sharing prompt, no capture),
    /// answered within `timeout` (realtimex-ai-app#3055 §2.2: the call's own + 2 s).
    pub async fn call_unstarted(
        self: &Arc<Self>,
        op: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        if !self.available() {
            return Err(ApiError::coded(
                503,
                "unavailable",
                "Remote Control's helper isn't available here",
            ));
        }
        self.touch();
        self.send_within(op, &params, timeout).await
    }

    async fn send_within(
        self: &Arc<Self>,
        op: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        self.ensure_child().await?;
        let generation = self.generation_running();
        let asked = Instant::now();
        let result = self.send_line(None, op, params, timeout).await;
        if op == "peer_offer" {
            match &result {
                Ok(answer) => logln!(
                    "[remote-control] live view {}: offer answered in {} ms",
                    answer.get("session").and_then(Value::as_u64).unwrap_or(0),
                    asked.elapsed().as_millis()
                ),
                Err(error) => logln!(
                    "[remote-control] live view offer failed after {} ms: {}",
                    asked.elapsed().as_millis(),
                    error.message
                ),
            }
        }
        // realtimex-link#17: a live view's offer the helper never answers means it is wedged.
        if op == "peer_offer" {
            if let (Err(error), Some(generation)) = (&result, generation) {
                if error.status == 504 {
                    self.end_wedged(generation, "offer-timeout");
                }
            }
        }
        result
    }

    /// Write one request to the running helper (only to generation `only`, when given: never to
    /// a newer one) and wait `timeout` for its answer. Never starts a helper.
    async fn send_line(
        &self,
        only: Option<u64>,
        op: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut line = Map::new();
        line.insert("id".into(), json!(id));
        line.insert("op".into(), json!(op));
        if let Some(fields) = params.as_object() {
            for (key, value) in fields {
                if key != "via" {
                    line.insert(key.clone(), value.clone());
                }
            }
        }
        // macOS login window (#11 I4): the job posts this one; only the daemon says so (C4).
        if crate::helper::input_via_job(op) {
            line.insert("via".into(), json!("job"));
        }
        let mut text = Value::Object(line).to_string();
        text.push('\n');
        let (reply, answer) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, reply);
        // realtimex-link#17 review: the deadline covers the stdin lock and the write too. A helper
        // that stops reading fills its pipe, and a write that waited forever would keep the
        // health check from ever timing out. `writing`: the generation a write started on and
        // hadn't finished, when the deadline came.
        let writing = std::sync::atomic::AtomicU64::new(0);
        let work = async {
            let written = match self.stdin.lock().await.as_mut() {
                Some((generation, _)) if only.is_some_and(|only| only != *generation) => false,
                // Flushed: under the service the pipe is an async file that buffers writes.
                Some((generation, stdin)) => {
                    writing.store(*generation, Ordering::SeqCst);
                    let done = stdin.write_all(text.as_bytes()).await.is_ok()
                        && stdin.flush().await.is_ok();
                    writing.store(0, Ordering::SeqCst);
                    done
                }
                None => false,
            };
            if !written {
                return Err(ApiError::new(502, "Remote Control helper exited"));
            }
            answer
                .await
                .unwrap_or_else(|_| Err(ApiError::new(502, "Remote Control helper exited")))
        };
        let result = tokio::time::timeout(timeout, work).await;
        // Whatever happened, this request no longer waits for an answer.
        self.pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        match result {
            Ok(result) => result,
            Err(_) => {
                let cut = writing.load(Ordering::SeqCst);
                if cut != 0 {
                    // A request cut off halfway leaves the helper's input unreadable: retire it.
                    self.end_wedged(cut, "stdin-blocked");
                }
                Err(ApiError::coded(
                    504,
                    HELPER_TIMEOUT,
                    format!("Remote Control {op} timed out"),
                ))
            }
        }
    }

    fn touch(&self) {
        self.inner().idle_deadline = Some(Instant::now() + IDLE_STOP);
    }

    async fn start(self: &Arc<Self>) -> Result<(), ApiError> {
        self.touch();
        let _guard = self.start_lock.lock().await;
        if self.started() {
            return Ok(());
        }
        // Only a headless GNOME Wayland session uses it; a count other than the default only.
        let count = self.virtual_displays.load(Ordering::SeqCst);
        let params = if count == DEFAULT_VIRTUAL_DISPLAYS {
            json!({})
        } else {
            json!({ "virtualDisplays": count })
        };
        self.send("start", &params).await?;
        self.inner().started = true;
        Ok(())
    }

    /// Start the session if needed, then run one primitive op.
    pub async fn call(self: &Arc<Self>, op: &str, params: Value) -> Result<Value, ApiError> {
        if !BOOKKEEPING_OPS.contains(&op) {
            self.inner().last_use = Some(Instant::now());
        }
        self.start().await?;
        match self.send(op, &params).await {
            Err(error) if session_closed(&error.message) => {
                // GNOME can close the session on its own (e.g. the user stops sharing).
                self.inner().started = false;
                self.start().await?;
                self.send(op, &params).await
            }
            other => other,
        }
    }

    /// Whether remote control can run here now, and why not: rtx-control's detection, then
    /// (macOS under the supervisor) a session bridge at the console (realtimex-link#13).
    pub fn availability(&self) -> (bool, Option<String>) {
        let detected = self.detected();
        if detected.binary.is_none() {
            return (false, detected.reason);
        }
        // A running helper has its bridge.
        if self.inner().running.is_none() {
            if let Some(reason) = crate::helper::session_unavailable() {
                return (false, Some(reason.to_string()));
            }
        }
        (true, None)
    }

    pub async fn status(self: &Arc<Self>) -> Value {
        let (available, reason) = self.availability();
        if !available {
            return json!({ "available": false, "reason": reason });
        }
        if self.inner().running.is_none() {
            return json!({ "available": true, "backend": "rtx-control", "active": false, "helper": self.helper_state() });
        }
        match self.send("status", &json!({})).await {
            Ok(result) => {
                json!({ "available": true, "backend": "rtx-control", "active": result.get("active"), "size": result.get("size"), "helper": self.helper_state() })
            }
            Err(error) => {
                json!({ "available": true, "backend": "rtx-control", "active": false, "error": error.message, "helper": self.helper_state() })
            }
        }
    }

    /// What the desktop still needs granted (macOS); None where nothing needs granting. A fresh
    /// process each time: macOS applies a grant to processes started after it.
    pub async fn permissions(self: &Arc<Self>) -> Result<Option<Value>, ApiError> {
        if !self.available() {
            return Ok(None);
        }
        let result = self.run_once("permissions", json!({})).await?;
        let screen = result
            .get("screenRecording")
            .cloned()
            .unwrap_or(Value::Null);
        let accessibility = result.get("accessibility").cloned().unwrap_or(Value::Null);
        if screen.is_null() && accessibility.is_null() {
            return Ok(None);
        }
        let granted = screen != Value::Bool(false) && accessibility != Value::Bool(false);
        let restart = {
            let mut inner = self.inner();
            let restart =
                granted && inner.last_permissions_granted == Some(false) && inner.running.is_some();
            inner.last_permissions_granted = Some(granted);
            restart
        };
        if restart {
            // Newly granted: restart the long-lived helper so capture and input get it too.
            self.dispose();
        }
        Ok(Some(json!({
            "screenRecording": screen,
            "accessibility": accessibility,
            "app": result.get("app").cloned().unwrap_or(Value::Null),
        })))
    }

    /// One request in a short-lived helper process, outside the long-lived session.
    async fn run_once(&self, op: &str, params: Value) -> Result<Value, ApiError> {
        let Some(binary) = self.detected().binary else {
            return Err(ApiError::coded(
                501,
                "unavailable",
                "Remote Control is not available here",
            ));
        };
        let mut child = Self::spawn_helper(&binary)?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| ApiError::new(502, "no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ApiError::new(502, "no stdout"))?;
        let mut line = json!({ "id": 1, "op": op });
        if let (Some(target), Some(fields)) = (line.as_object_mut(), params.as_object()) {
            target.extend(fields.clone());
        }
        let work = async {
            stdin
                .write_all(format!("{line}\n").as_bytes())
                .await
                .map_err(|e| ApiError::new(502, e.to_string()))?;
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(text)) = lines.next_line().await {
                let Ok(message) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if message.get("id").and_then(Value::as_u64) != Some(1) {
                    continue;
                }
                return if message.get("ok") == Some(&Value::Bool(true)) {
                    Ok(message)
                } else {
                    Err(helper_error(
                        &message,
                        &format!("Remote Control {op} failed"),
                    ))
                };
            }
            Err(ApiError::new(502, "Remote Control helper exited"))
        };
        let result = tokio::time::timeout(REQUEST_TIMEOUT, work)
            .await
            .unwrap_or_else(|_| Err(ApiError::new(504, format!("Remote Control {op} timed out"))));
        drop(stdin);
        let _ = child.kill().await;
        result
    }

    /// Show the system prompt for one permission and open its settings pane.
    pub async fn request_permission(&self, name: &str) -> Result<(), ApiError> {
        if !self.available() {
            return Err(ApiError::bad_request("Nothing to grant on this desktop"));
        }
        self.run_once("request_permission", json!({ "name": name }))
            .await
            .map(|_| ())
    }

    pub async fn stop(self: &Arc<Self>) -> Result<(), ApiError> {
        self.inner().idle_deadline = None;
        let running = {
            let mut inner = self.inner();
            if inner.running.is_none() || !inner.started {
                return Ok(());
            }
            inner.started = false;
            true
        };
        if running {
            self.send("stop", &json!({})).await?;
        }
        Ok(())
    }

    /// Under the service, end the helper once another session takes the console (sign-in, user
    /// switch, log off): the next request starts one in that session.
    fn follow_console(self: &Arc<Self>, generation: u64, session: u32) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CONSOLE_CHECK).await;
                let Some(backend) = weak.upgrade() else { return };
                let current = backend.inner().running.as_ref().map(|r| r.generation);
                if current != Some(generation) {
                    return;
                }
                if crate::helper::console_session() != Some(session) {
                    logln!("[remote-control] another session has the console: ending the helper");
                    backend.dispose();
                    return;
                }
            }
        });
    }

    /// Kill the helper now; its live views end.
    pub fn dispose(&self) {
        let (running, peers) = {
            let mut inner = self.inner();
            inner.idle_deadline = None;
            inner.started = false;
            (
                inner.running.take(),
                inner.open_peers.drain().collect::<Vec<_>>(),
            )
        };
        if let Some(mut running) = running {
            running.child.start_kill();
        }
        for session in peers {
            self.emit(json!({ "event": "peer_state", "session": session, "state": "closed" }));
        }
    }
}

/// Reap a helper whose stdout closed, and say so when it exited because its screen capture
/// stalled (the log otherwise shows only that it exited).
async fn report_exit(mut child: crate::helper::Child) {
    let waited = tokio::time::timeout(EXIT_REAP, child.wait()).await;
    let code = match waited {
        Ok(code) => code,
        // It closed stdout but keeps running: it is no use any more.
        Err(_) => {
            child.start_kill();
            child.wait().await
        }
    };
    if let Some(code) = code {
        if code == CONTROL_EXIT_CAPTURE_STALLED {
            logln!(
                "[remote-control] helper exited: its screen capture stalled; the next request starts a new one"
            );
        }
    }
}

/// Which of HealthLimits' view rules a `health` answer breaks, if any (realtimex-link#17).
fn view_problem(reply: &Value, limits: &HealthLimits) -> Option<String> {
    let ms = |view: &Value, field: &str| view.get(field).and_then(Value::as_u64);
    // Across views: a viewer that closes its view at 20 s and opens another doesn't reset it.
    if let Some(failing) = reply.get("captureFailing").filter(|v| v.is_object()) {
        let limit = limits.capture.as_millis() as u64;
        if ms(failing, "forMs").is_some_and(|ms| ms > limit)
            && ms(failing, "lastMs").is_some_and(|ms| ms < limit)
        {
            return Some("capture-failing".into());
        }
    }
    for view in reply.get("peers").and_then(Value::as_array)? {
        let session = ms(view, "session").unwrap_or(0);
        if view.get("connected") == Some(&Value::Bool(true)) {
            // No frame answered yet: since it connected.
            let quiet = ms(view, "frameAgeMs").or_else(|| ms(view, "connectedMs"));
            if quiet.is_some_and(|quiet| quiet > limits.frames.as_millis() as u64) {
                return Some(format!("view-no-frames (live view {session})"));
            }
        } else if ms(view, "ageMs").is_some_and(|age| age > limits.connect.as_millis() as u64) {
            return Some(format!("view-not-connected (live view {session})"));
        }
    }
    None
}

/// What an ended helper looked like (realtimex-link#17): how long it ran, its binary then and
/// now, its last stderr line and, on Linux, its threads and open files.
fn diagnostics(spawned: &Spawned, last_stderr: Option<&str>) -> String {
    let now = FileStamp::of(&spawned.binary);
    let mut text = format!(
        "pid={} uptime={}s binary={} at start {}, now {}{}",
        spawned.pid.map_or("?".to_string(), |pid| pid.to_string()),
        spawned.at.elapsed().as_secs(),
        spawned.binary.display(),
        FileStamp::describe(spawned.file),
        FileStamp::describe(now),
        if now != spawned.file { " (REPLACED)" } else { "" },
    );
    #[cfg(target_os = "linux")]
    if let Some(pid) = spawned.pid {
        text.push_str(&linux_process_state(pid));
    }
    if let Some(line) = last_stderr {
        text.push_str(&format!("; last stderr: {line}"));
    }
    text
}

/// Threads by where each waits (`wchan`) and open files, deleted ones counted apart.
#[cfg(target_os = "linux")]
fn linux_process_state(pid: u32) -> String {
    let mut waits: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let tasks = format!("/proc/{pid}/task");
    if let Ok(entries) = std::fs::read_dir(&tasks) {
        for entry in entries.flatten() {
            let wchan = std::fs::read_to_string(entry.path().join("wchan"))
                .map(|w| w.trim().to_string())
                .ok()
                .filter(|w| !w.is_empty())
                .unwrap_or_else(|| "-".to_string());
            *waits.entry(wchan).or_default() += 1;
        }
    }
    let threads: usize = waits.values().sum();
    let waits = waits
        .iter()
        .map(|(wchan, count)| format!("{wchan}x{count}"))
        .collect::<Vec<_>>()
        .join(",");
    let (mut fds, mut deleted) = (0, 0);
    if let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
        for entry in entries.flatten() {
            fds += 1;
            if std::fs::read_link(entry.path())
                .is_ok_and(|target| target.to_string_lossy().ends_with("(deleted)"))
            {
                deleted += 1;
            }
        }
    }
    format!(" threads={threads} [{waits}] fds={fds} deleted_fds={deleted}")
}

fn session_closed(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("session is not started")
        || lower.contains("session closed")
        || lower.contains("session is closed")
}

/// A helper that didn't start, as the API answers it: no session bridge at the console
/// (realtimex-link#13) is its own code, 503 `no-session-bridge`; anything else 502.
fn helper_did_not_start(error: std::io::Error) -> ApiError {
    if error.to_string() == crate::unattended::NO_SESSION_BRIDGE {
        return ApiError::coded(
            503,
            crate::unattended::NO_SESSION_BRIDGE,
            "Remote control isn't available on this computer right now: no session has RealTimeX Link's helper",
        );
    }
    ApiError::new(502, format!("Remote Control helper did not start: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_session_bridge_is_its_own_code_and_other_start_failures_stay_unavailable() {
        let error = helper_did_not_start(std::io::Error::other(crate::unattended::NO_SESSION_BRIDGE));
        assert_eq!((error.status, error.code_or_status()), (503, "no-session-bridge".into()));
        let body = error.body();
        assert_eq!(body["retry"], "after");
        assert!(body["suggestion"].as_str().unwrap().contains("isn't available on this computer right now"));
        let other = helper_did_not_start(std::io::Error::other("the session's bridge didn't start the helper"));
        assert_eq!((other.status, other.code_or_status()), (502, "unavailable".into()));
        assert!(other.message.starts_with("Remote Control helper did not start: "));
    }

    /// Elsewhere than macOS under the supervisor, a detected helper is available.
    #[tokio::test]
    async fn a_detected_helper_is_available_without_a_supervisor() {
        let backend = Backend::with_detected(Detected {
            binary: Some(PathBuf::from("/nonexistent/rtx-control")),
            reason: None,
            code: None,
        });
        assert_eq!(backend.availability(), (true, None));
        let missing = Backend::with_detected(Detected {
            binary: None,
            reason: Some("not installed".into()),
            code: None,
        });
        assert_eq!(missing.availability(), (false, Some("not installed".into())));
    }

    #[test]
    fn helper_failures_answer_with_the_status_of_their_code() {
        let failed = |code: &str| helper_error(&json!({ "ok": false, "error": "no", "code": code }), "x");
        assert_eq!(failed("display-not-found").status, 404);
        assert_eq!(failed("window-not-found").status, 404);
        assert_eq!(failed("unsupported").status, 501);
        assert_eq!(failed("screen-locked").status, 423);
        assert_eq!(failed("input-blocked").status, 409);
        assert_eq!(failed("focus-refused").status, 409);
        let uncoded = helper_error(&json!({ "ok": false, "error": "it broke" }), "x");
        assert_eq!((uncoded.status, uncoded.code_or_status()), (502, "unavailable".into()));
    }

    /// A stand-in for rtx-control: answers every request, and exits with rtx-control's stall
    /// code on op "stall". Each start is counted in `spawns` next to it.
    #[cfg(unix)]
    fn fake_helper(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("rtx-control");
        let spawns = dir.join("spawns");
        let script = format!(
            r#"#!/bin/sh
echo started >> '{spawns}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in
    *'"op":"stall"'*) exit {code} ;;
  esac
  printf '{{"id":%s,"ok":true}}\n' "$id"
done
"#,
            spawns = spawns.display(),
            code = CONTROL_EXIT_CAPTURE_STALLED,
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_helper_that_exits_is_started_again_by_the_next_request() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Backend::with_detected(Detected {
            binary: Some(fake_helper(dir.path())),
            reason: None,
            code: None,
        });
        backend.call("screenshot", json!({})).await.unwrap();
        assert!(backend.started());

        // The helper exits while answering (as rtx-control does when its capture stalls): that
        // request fails at once, not after the request timeout, and the session is over.
        let at = Instant::now();
        let error = backend.call("stall", json!({})).await.unwrap_err();
        assert_eq!(error.status, 502, "{}", error.message);
        assert!(error.message.contains("exited"), "{}", error.message);
        assert!(at.elapsed() < REQUEST_TIMEOUT);
        assert!(!backend.started());

        // The next request starts a new helper and is answered by it; so is the one after.
        backend.call("screenshot", json!({})).await.unwrap();
        backend.call("screenshot", json!({})).await.unwrap();
        assert!(backend.started());
        let spawns = std::fs::read_to_string(dir.path().join("spawns")).unwrap();
        assert_eq!(spawns.lines().count(), 2, "{spawns}");
    }

    /// A stand-in for rtx-control (realtimex-link#17) whose `health` answer is `health` (a JSON
    /// line with `ID` for the id; empty: no answer at all) and which never answers `peer_offer`.
    #[cfg(unix)]
    fn health_helper(dir: &Path, health: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("rtx-control");
        let health = if health.is_empty() {
            ":".to_string()
        } else {
            format!("printf '%s\\n' '{}' | sed \"s/ID/$id/\"", health)
        };
        let script = format!(
            r#"#!/bin/sh
echo started >> '{spawns}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in
    *'"op":"health"'*) {health} ;;
    *'"op":"peer_offer"'*) : ;;
    *) printf '{{"id":%s,"ok":true}}\n' "$id" ;;
  esac
done
"#,
            spawns = dir.join("spawns").display(),
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    fn quick_limits() -> HealthLimits {
        HealthLimits {
            // A shell stand-in answers in milliseconds, but slower under load: room for that.
            interval: Duration::from_millis(400),
            // Parallel tests slow the shell stand-ins: 300 ms ended healthy ones at times.
            timeout: Duration::from_millis(800),
            misses: 2,
            offer: Duration::from_millis(300),
            request: REQUEST_TIMEOUT,
            connect: Duration::from_secs(45),
            frames: Duration::from_secs(20),
            capture: Duration::from_secs(1),
        }
    }

    #[cfg(unix)]
    async fn backend_with(dir: &Path, health: &str) -> Arc<Backend> {
        let backend = Backend::with_detected(Detected {
            binary: Some(health_helper(dir, health)),
            reason: None,
            code: None,
        });
        backend.set_health_limits(quick_limits());
        backend
    }

    /// Wait (at most 5 s) until the helper was ended, and say why.
    #[cfg(unix)]
    async fn ended_for(backend: &Backend) -> Option<String> {
        ended_after(backend, 0).await
    }

    /// The same, for an ending after `before` endings already counted.
    #[cfg(unix)]
    async fn ended_after(backend: &Backend, before: u64) -> Option<String> {
        for _ in 0..100 {
            let state = backend.helper_state();
            if state["restarts"].as_u64().unwrap_or(0) > before {
                return state["lastRestart"]["reason"].as_str().map(str::to_string);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_helper_that_stops_answering_health_is_ended_and_the_next_request_starts_another() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with(dir.path(), "").await;
        backend.call("screenshot", json!({})).await.unwrap();
        assert_ne!(backend.helper_state()["state"], "stopped");
        assert_eq!(ended_for(&backend).await.as_deref(), Some("unresponsive"));
        assert_eq!(backend.helper_state()["state"], "stopped");
        assert!(!backend.started());
        backend.call("screenshot", json!({})).await.unwrap();
        let spawns = std::fs::read_to_string(dir.path().join("spawns")).unwrap();
        assert_eq!(spawns.lines().count(), 2, "{spawns}");
    }

    /// Review of !24: a helper that stops reading stdin fills its pipe. The write is under the
    /// request's deadline too: the helper is retired, and the next request starts a new one.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_helper_that_stops_reading_is_ended_even_with_its_pipe_full() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rtx-control");
        let script = format!(
            r#"#!/bin/sh
echo started >> '{spawns}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  case "$line" in
    *'"op":"freeze"'*) exec sleep 600 ;;
  esac
  printf '{{"id":%s,"ok":true}}\n' "$id"
done
"#,
            spawns = dir.path().join("spawns").display(),
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let backend = Backend::with_detected(Detected {
            binary: Some(path),
            reason: None,
            code: None,
        });
        backend.set_health_limits(quick_limits());
        // A running helper to freeze. Under load the 300 ms health check can end the first one
        // before it answers: then the next request starts another.
        let mut started = Err(ApiError::new(500, "not tried"));
        for _ in 0..3 {
            started = backend.call("screenshot", json!({})).await;
            if started.is_ok() {
                break;
            }
        }
        if let Err(error) = started {
            panic!("first request: {} {}", error.status, error.message);
        }
        let before = backend.helper_state()["restarts"].as_u64().unwrap_or(0);
        let _ = backend
            .call_unstarted("freeze", json!({}), Duration::from_millis(200))
            .await;
        // Far more than a pipe holds: this write can't finish.
        let at = Instant::now();
        let big = "x".repeat(1024 * 1024);
        let error = backend
            .call_unstarted("big", json!({ "data": big }), Duration::from_millis(500))
            .await
            .unwrap_err();
        // 504 when its own deadline cut the write; 502 when the watchdog ended the helper first.
        assert!(matches!(error.status, 502 | 504), "{}: {}", error.status, error.message);
        assert!(at.elapsed() < Duration::from_secs(3), "{:?}", at.elapsed());
        let reason = ended_after(&backend, before).await;
        assert!(
            matches!(reason.as_deref(), Some("stdin-blocked") | Some("unresponsive")),
            "{reason:?}"
        );
        assert!(backend.pending.lock().unwrap().is_empty());
        backend.call("screenshot", json!({})).await.unwrap();
        let spawns = std::fs::read_to_string(dir.path().join("spawns")).unwrap();
        // One more than the frozen helper (more if a first one was ended before answering).
        assert!(spawns.lines().count() >= 2, "{spawns}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unanswered_offer_ends_the_helper() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with(dir.path(), r#"{"id":ID,"ok":true,"peers":[]}"#).await;
        let error = backend.call("peer_offer", json!({ "sdp": "v=0" })).await.unwrap_err();
        assert_eq!(error.status, 504, "{}", error.message);
        assert_eq!(error.code.as_deref(), Some(HELPER_TIMEOUT));
        assert_eq!(ended_for(&backend).await.as_deref(), Some("offer-timeout"));
    }

    /// QA of !24: a stopped helper still holds its desktop session. Ending it resumes it so its
    /// SIGTERM acts, and the next helper starts only once it is gone (not 5 ms after the kill).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopped_helper_is_gone_before_the_next_one_starts() {
        let dir = tempfile::tempdir().unwrap();
        let (path, log) = trapping_helper(dir.path());
        let backend = Backend::with_detected(Detected {
            binary: Some(path),
            reason: None,
            code: None,
        });
        backend.set_health_limits(quick_limits());
        backend.call("screenshot", json!({})).await.unwrap();
        let pid = backend.helper_state()["pid"].as_u64().unwrap();
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGSTOP);
        }
        assert_eq!(ended_for(&backend).await.as_deref(), Some("unresponsive"));
        backend.call("screenshot", json!({})).await.unwrap();
        let lines: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_old_gone_before_next(&lines, pid);
        backend.dispose();
    }

    /// A stand-in that logs "started PID" and, on SIGTERM, "exited PID" a moment later.
    #[cfg(unix)]
    fn trapping_helper(dir: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("rtx-control");
        let log = dir.join("spawns");
        let script = format!(
            r#"#!/bin/sh
echo "started $$" >> '{log}'
trap 'sleep 0.3; echo "exited $$" >> "{log}"; exit 0' TERM
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9]*\).*/\1/')
  printf '{{"id":%s,"ok":true,"peers":[]}}\n' "$id"
done
"#,
            log = log.display(),
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        (path, log)
    }

    /// The log of `trapping_helper`: A started, A exited, and only then B started.
    #[cfg(unix)]
    fn assert_old_gone_before_next(lines: &[String], pid: u64) {
        let started: Vec<usize> = (0..lines.len())
            .filter(|&i| lines[i].starts_with("started "))
            .collect();
        assert_eq!(started.len(), 2, "{lines:?}");
        assert_eq!(lines[started[0]], format!("started {pid}"), "{lines:?}");
        let exited = lines.iter().position(|line| *line == format!("exited {pid}"));
        assert!(exited.is_some_and(|at| at < started[1]), "{lines:?}");
    }

    /// Review of !24 (QA round): a request that arrives while the helper is being ended, after
    /// `running` was taken and before it was told to stop, still waits for it to be gone.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_during_the_ending_waits_for_the_old_helper() {
        let dir = tempfile::tempdir().unwrap();
        let (path, log) = trapping_helper(dir.path());
        let backend = Backend::with_detected(Detected {
            binary: Some(path),
            reason: None,
            code: None,
        });
        backend.set_health_limits(quick_limits());
        backend.call("screenshot", json!({})).await.unwrap();
        let pid = backend.helper_state()["pid"].as_u64().unwrap();
        let pause = Arc::new((std::sync::Barrier::new(2), std::sync::Barrier::new(2)));
        *backend.retire_pause.lock().unwrap() = Some(pause.clone());
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGSTOP);
        }
        // The watchdog is now ending it, held between taking `running` and stopping it.
        let reached = pause.clone();
        tokio::task::spawn_blocking(move || reached.0.wait()).await.unwrap();
        assert_eq!(backend.helper_state()["state"], "stopped");
        let next = {
            let backend = backend.clone();
            tokio::spawn(async move { backend.call("screenshot", json!({})).await })
        };
        tokio::time::sleep(Duration::from_millis(700)).await;
        let lines = std::fs::read_to_string(&log).unwrap();
        assert_eq!(lines.lines().count(), 1, "a new helper started early: {lines}");
        let release = pause.clone();
        tokio::task::spawn_blocking(move || release.1.wait()).await.unwrap();
        next.await.unwrap().unwrap();
        let lines: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_old_gone_before_next(&lines, pid);
        backend.dispose();
    }

    /// QA F1 with the viewer's own 20 s close: captures keep failing for an unknown reason while
    /// views come and go. No view is open when it is judged; the helper is still ended.
    #[cfg(unix)]
    #[tokio::test]
    async fn captures_failing_across_views_end_the_helper() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with(
            dir.path(),
            r#"{"id":ID,"ok":true,"peers":[],"captureFailing":{"forMs":19000,"lastMs":200}}"#,
        )
        .await;
        let _ = backend.call("screenshot", json!({})).await;
        assert_eq!(ended_for(&backend).await.as_deref(), Some("capture-failing"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_view_that_never_connects_ends_the_helper() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with(
            dir.path(),
            r#"{"id":ID,"ok":true,"peers":[{"session":1,"connected":false,"ageMs":46000,"connectedMs":null,"frameAgeMs":null}]}"#,
        )
        .await;
        // Starts the helper; its first health check may end it before this is answered.
        let _ = backend.call("screenshot", json!({})).await;
        assert_eq!(ended_for(&backend).await.as_deref(), Some("view-not-connected (live view 1)"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_connected_view_without_frames_ends_the_helper() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with(
            dir.path(),
            r#"{"id":ID,"ok":true,"peers":[{"session":2,"connected":true,"ageMs":30000,"connectedMs":25000,"frameAgeMs":21000}]}"#,
        )
        .await;
        // Starts the helper; its first health check may end it before this is answered.
        let _ = backend.call("screenshot", json!({})).await;
        assert_eq!(ended_for(&backend).await.as_deref(), Some("view-no-frames (live view 2)"));
    }

    /// Healthy views, or an older helper without `health` (`unknown op`): it keeps running, and
    /// the checks don't count as use (the idle stop isn't pushed back).
    #[cfg(unix)]
    #[tokio::test]
    async fn healthy_or_older_helpers_keep_running_and_checks_are_not_use() {
        for health in [
            r#"{"id":ID,"ok":true,"peers":[{"session":1,"connected":true,"ageMs":9000,"connectedMs":8000,"frameAgeMs":40},{"session":3,"connected":false,"ageMs":2000}]}"#,
            r#"{"id":ID,"ok":false,"error":"unknown op health"}"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let backend = backend_with(dir.path(), health).await;
            backend.call("screenshot", json!({})).await.unwrap();
            let deadline = backend.inner().idle_deadline;
            let used = backend.inner().last_use;
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let state = backend.helper_state();
            assert_eq!(state["state"], "running", "{health}: {state}");
            assert_eq!(state["restarts"], 0, "{health}: {state}");
            assert_eq!(backend.inner().idle_deadline, deadline);
            assert_eq!(backend.inner().last_use, used);
            backend.dispose();
        }
    }

    #[test]
    fn view_rules_read_the_health_answer() {
        let limits = HealthLimits::default();
        let views = |peers: Value| view_problem(&json!({ "peers": peers }), &limits);
        assert_eq!(views(json!([])), None);
        // Connected, no frame answered yet: counted from when it connected.
        assert_eq!(
            views(json!([{ "session": 4, "connected": true, "connectedMs": 21000, "frameAgeMs": null }])),
            Some("view-no-frames (live view 4)".into())
        );
        assert_eq!(
            views(json!([{ "session": 4, "connected": true, "connectedMs": 5000, "frameAgeMs": null }])),
            None
        );
        assert_eq!(
            views(json!([{ "session": 5, "connected": false, "ageMs": 44000 }])),
            None
        );
        // Unknown capture failures, across views: long enough and still happening.
        let failing = |for_ms: u64, last_ms: u64| {
            view_problem(
                &json!({ "peers": [], "captureFailing": { "forMs": for_ms, "lastMs": last_ms } }),
                &limits,
            )
        };
        assert_eq!(failing(16000, 100), Some("capture-failing".into()));
        assert_eq!(failing(14000, 100), None);
        // Long over: no view has asked since.
        assert_eq!(failing(16000, 60000), None);
        assert_eq!(
            view_problem(&json!({ "peers": [], "captureFailing": null }), &limits),
            None
        );
        // An older helper's `unknown op` has no views: nothing to judge.
        assert_eq!(view_problem(&json!({ "error": "unknown op" }), &limits), None);
    }
}
