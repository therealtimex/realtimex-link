//! The session bridge (#11 M5, I4–I6; Addendum 5): `rtx-link --launchd session` →
//! `rtx-linkd launchd-session --input-fd N`, one per GUI session: root at the login window,
//! the session's user in Aqua.
//!
//! It says hello on the supervisor's socket, which hands the connection to the owner's daemon.
//! On that connection (JSON lines):
//! - bridge → daemon: `status {onConsole, secureInput}`, now and whenever it changes;
//!   `started` with a new connection for the helper's lines (SCM_RIGHTS), or `failed`; `ended`
//!   when that helper exited;
//! - daemon → bridge: `start {session}`, `stop`, `exit` (another version: launchd starts this job
//!   again from the refreshed copy).
//!
//! It runs rtx-control as its child and carries its lines, passing only what M5 allows in its
//! kind of session. rtx-control inherits the input channel to the job (`--input-fd`, C1) for the
//! requests the daemon marks `via:job`; when a helper ends, however it ends, the bridge tells
//! the job to release everything (C3). Nothing typed is logged here (I7).

use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{jobinput, os, policy};
use crate::unattended::{Request, MACOS_SOCKET};

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSessionCopyCurrentDictionary() -> *const std::ffi::c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(object: *const std::ffi::c_void);
    fn CFDictionaryGetValue(
        dictionary: *const std::ffi::c_void,
        key: *const std::ffi::c_void,
    ) -> *const std::ffi::c_void;
    fn CFStringCreateWithCString(
        allocator: *const std::ffi::c_void,
        text: *const libc::c_char,
        encoding: u32,
    ) -> *const std::ffi::c_void;
    fn CFNumberGetValue(
        number: *const std::ffi::c_void,
        kind: isize,
        value: *mut std::ffi::c_void,
    ) -> bool;
    fn CFGetTypeID(object: *const std::ffi::c_void) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(boolean: *const std::ffi::c_void) -> bool;
}

/// This session's console state: whether it has the console, and whether the login window holds
/// Secure Input (I4: the job posts then): loginwindow, or SecurityAgent for its password field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Console {
    pub on_console: bool,
    pub secure_input: bool,
}

fn console() -> Console {
    // SAFETY: CF calls on a dictionary this function owns and releases; keys made and released.
    unsafe {
        let dictionary = CGSessionCopyCurrentDictionary();
        if dictionary.is_null() {
            return Console::default();
        }
        let key = |name: &std::ffi::CStr| {
            CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), 0x0800_0100)
        };
        let on_key = key(c"kCGSSessionOnConsoleKey");
        let secure_key = key(c"kCGSSessionSecureInputPID");
        let locked_key = key(c"CGSSessionScreenIsLocked");
        let on = CFDictionaryGetValue(dictionary, on_key);
        let secure = CFDictionaryGetValue(dictionary, secure_key);
        let locked = CFDictionaryGetValue(dictionary, locked_key);
        // A number (1) in the session dictionary, or a boolean: either counts.
        let number = |value: *const std::ffi::c_void| -> Option<i32> {
            if value.is_null() {
                return None;
            }
            if CFGetTypeID(value) == CFBooleanGetTypeID() {
                return Some(i32::from(CFBooleanGetValue(value)));
            }
            let mut out: i32 = 0;
            // kCFNumberSInt32Type
            (CFGetTypeID(value) == CFNumberGetTypeID()
                && CFNumberGetValue(value, 3, (&mut out as *mut i32).cast()))
            .then_some(out)
        };
        let on_console = number(on).is_some_and(|value| value != 0);
        // The job posts only at the login window (this bridge is root's) or a locked screen
        // (Addendum 6): an administrator's password dialog in an unlocked session also holds
        // Secure Input through SecurityAgent, and stays on CGEventPost.
        // SAFETY: a plain getter.
        let login_window = libc::getuid() == 0;
        let screen_locked = number(locked).is_some_and(|value| value != 0);
        let secure_input = (login_window || screen_locked)
            && number(secure).is_some_and(|pid| {
                pid > 0
                    && os::process_path(pid)
                        .as_deref()
                        .is_some_and(policy::login_ui)
            });
        CFRelease(on_key);
        CFRelease(secure_key);
        CFRelease(locked_key);
        CFRelease(dictionary);
        Console {
            on_console,
            secure_input,
        }
    }
}

/// The bridge's log (launchd gives it no stderr): `/Library/Logs/RealTimeX Link/session.log` at
/// the login window (root), `~/Library/Logs/RealTimeX Link/session.log` in a user's session.
/// Nothing typed goes here (I7): only what the bridge did.
fn log(line: &str) {
    use std::os::unix::fs::OpenOptionsExt;
    // SAFETY: a plain getter.
    let root = unsafe { libc::getuid() } == 0;
    let dir = if root {
        std::path::PathBuf::from("/Library/Logs/RealTimeX Link")
    } else {
        std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join("Library/Logs/RealTimeX Link")
    };
    if root {
        if os::root_dir(&dir, 0o755).is_err() {
            return;
        }
    } else if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o644)
        .open(dir.join("session.log"))
    {
        let _ = writeln!(file, "{seconds} [{}] {line}", std::process::id());
    }
}

/// A connection that lasted this long was taken by the owner's daemon: a refused one (the
/// supervisor's signature check, or no daemon yet) closes at once.
const ANSWERED_AFTER: Duration = Duration::from_secs(5);

/// How one connection to the owner's daemon ended.
enum Ended {
    /// It was taken (it lasted, or the daemon sent something), then closed; with the error that
    /// ended it, if one did.
    Answered(Option<String>),
    /// Closed, or failed after connecting, without an answer.
    Unanswered(String),
    /// No supervisor to connect to.
    NoSupervisor(std::io::Error),
}

pub fn run(args: &[String]) -> ! {
    // This bridge's own executable as it started: an update puts a new root copy at the same
    // path and removes this one (realtimex-link#13).
    let executable = std::env::current_exe().ok();
    let started_as = executable.as_deref().and_then(policy::file_identity);
    let input: Option<RawFd> = args
        .iter()
        .position(|arg| arg == "--input-fd")
        .and_then(|i| args.get(i + 1))
        .and_then(|fd| fd.parse().ok());
    // SAFETY: the job's channel, handed down by rtx-link; owned here, close-on-exec (C1).
    let input = input.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    if let Some(input) = &input {
        let _ = os::set_cloexec(input.as_raw_fd(), true);
    }
    let input = Arc::new(input);
    log(&format!("started (input channel: {})", input.is_some()));
    // Failed attempts in a row (for the log), and connections closed without an answer in a row.
    let (mut failures, mut unanswered) = (0u32, 0u32);
    loop {
        let quiet = !policy::log_attempt(failures + 1);
        let ended = serve(&input, quiet);
        let why = match ended {
            Ended::Answered(error) => {
                match error {
                    None => log("the connection to the owner's daemon closed"),
                    Some(error) => log(&format!("connection: {error}")),
                }
                (failures, unanswered) = (0, 0);
                None
            }
            Ended::Unanswered(why) => {
                unanswered += 1;
                Some(why)
            }
            Ended::NoSupervisor(error) => Some(format!("no supervisor: {error}")),
        };
        if let Some(why) = why {
            failures += 1;
            if policy::log_attempt(failures) {
                log(&format!("connection: {why} ({failures} in a row)"));
            }
            let replaced = policy::executable_replaced(
                started_as,
                executable.as_deref().and_then(policy::file_identity),
            );
            match policy::after_unanswered(replaced, unanswered) {
                policy::AfterClose::Retry => {}
                policy::AfterClose::ExecutableReplaced => {
                    log("this bridge's executable was replaced or removed (an update): exiting so launchd starts the new copy");
                    release(&input);
                    std::process::exit(1);
                }
                policy::AfterClose::TooManyCloses => {
                    log(&format!(
                        "the supervisor closed {unanswered} connections in a row without an answer: exiting so launchd starts this bridge again"
                    ));
                    release(&input);
                    std::process::exit(1);
                }
            }
        }
        // No supervisor yet, or no owner's daemon: try again.
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// One connection to the owner's daemon, until it closes. `quiet`: don't log the hello (a
/// repeated failure).
fn serve(input: &Arc<Option<OwnedFd>>, quiet: bool) -> Ended {
    let stream = match UnixStream::connect(MACOS_SOCKET) {
        Ok(stream) => stream,
        Err(error) => return Ended::NoSupervisor(error),
    };
    let connected = std::time::Instant::now();
    let answered = std::sync::atomic::AtomicBool::new(false);
    let result = converse(&stream, input, quiet, &answered);
    if answered.load(std::sync::atomic::Ordering::Relaxed) || connected.elapsed() >= ANSWERED_AFTER
    {
        return Ended::Answered(result.err().map(|error| error.to_string()));
    }
    Ended::Unanswered(match result {
        Ok(()) => "closed without an answer".into(),
        Err(error) => error.to_string(),
    })
}

/// The conversation on one connection; `answered` is set once the daemon sends anything.
fn converse(
    stream: &UnixStream,
    input: &Arc<Option<OwnedFd>>,
    quiet: bool,
    answered: &std::sync::atomic::AtomicBool,
) -> std::io::Result<()> {
    let mut now = console();
    let hello = Request::Bridge {
        version: env!("CARGO_PKG_VERSION").to_string(),
        on_console: now.on_console,
    };
    send(stream, &serde_json::to_value(&hello).unwrap_or_default())?;
    send_status(stream, now)?;
    if !quiet {
        log(&format!(
            "hello sent (on console: {}, secure input: {})",
            now.on_console, now.secure_input
        ));
    }
    let helper: Arc<Mutex<Option<Helper>>> = Arc::new(Mutex::new(None));
    // Until this connection ends: the console thread stops with it.
    let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
    // Console changes, every second (M5): reported, and the job releases on any change (I6).
    {
        let stream = stream.try_clone()?;
        let input = input.clone();
        let helper = helper.clone();
        let alive = alive.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            if !alive.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let next = console();
            if next != now {
                log(&format!(
                    "console: on {}, secure input {}",
                    next.on_console, next.secure_input
                ));
                now = next;
                release(&input);
                if send_status(&stream, now).is_err() {
                    break;
                }
            }
            // A helper that ended on its own: the job lets go of what it held (C3).
            let mut slot = helper.lock().unwrap_or_else(|p| p.into_inner());
            if slot.as_mut().is_some_and(Helper::ended) {
                *slot = None;
                release(&input);
                if send(&stream, &serde_json::json!({"op": "ended"})).is_err() {
                    break;
                }
            }
        });
    }
    let reader = BufReader::new(stream.try_clone()?);
    for line in reader.lines() {
        let line = line?;
        answered.store(true, std::sync::atomic::Ordering::Relaxed);
        let message: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
        match message.get("op").and_then(|op| op.as_str()) {
            Some("start") => {
                let session = match message.get("session").and_then(|s| s.as_str()) {
                    Some("owner") => policy::Session::Owner,
                    Some("other") => policy::Session::Other,
                    _ => policy::Session::LoginWindow,
                };
                let mut slot = helper.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(old) = slot.take() {
                    old.end();
                    release(input);
                }
                match Helper::start(session, input) {
                    Ok((started, theirs)) => {
                        log(&format!("helper started for a {session:?} session"));
                        os::send_fd(
                            stream.as_raw_fd(),
                            theirs.as_raw_fd(),
                            b"{\"op\":\"started\"}\n",
                        )?;
                        *slot = Some(started);
                    }
                    Err(error) => {
                        log(&format!("the helper didn't start: {error}"));
                        send(
                            &stream,
                            &serde_json::json!({"op": "failed", "error": error.to_string()}),
                        )?
                    }
                }
            }
            Some("stop") => {
                if let Some(old) = helper.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    old.end();
                }
                release(input);
            }
            Some("exit") => {
                log("another version: exiting so launchd starts the new copy");
                release(input);
                std::process::exit(1);
            }
            _ => {}
        }
    }
    alive.store(false, std::sync::atomic::Ordering::Relaxed);
    if let Some(old) = helper.lock().unwrap_or_else(|p| p.into_inner()).take() {
        old.end();
    }
    release(input);
    Ok(())
}

fn send(mut stream: &UnixStream, value: &serde_json::Value) -> std::io::Result<()> {
    let mut text = value.to_string();
    text.push('\n');
    stream.write_all(text.as_bytes())
}

fn send_status(stream: &UnixStream, console: Console) -> std::io::Result<()> {
    send(
        stream,
        &serde_json::json!({"op": "status", "onConsole": console.on_console, "secureInput": console.secure_input}),
    )
}

/// Tell the job to let go of every key and button and clear the global flags (I6, C3).
fn release(input: &Option<OwnedFd>) {
    if let Some(input) = input {
        let message = jobinput::Event::Release.encode();
        // SAFETY: a datagram on the SOCK_DGRAM socketpair this process holds.
        unsafe { libc::send(input.as_raw_fd(), message.as_ptr().cast(), message.len(), 0) };
    }
}

/// rtx-control, with the bridge carrying its lines.
struct Helper {
    child: Child,
}

impl Helper {
    /// Start rtx-control and the relay; returns the daemon's end of the new connection.
    fn start(
        session: policy::Session,
        input: &Arc<Option<OwnedFd>>,
    ) -> std::io::Result<(Helper, OwnedFd)> {
        let control = std::env::current_exe()?
            .parent()
            .map(|dir| dir.join("rtx-control"))
            .ok_or_else(|| std::io::Error::other("no folder"))?;
        let (ours, theirs) = os::socketpair(libc::SOCK_STREAM)?;
        let mut command = crate::util::command(control);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let channel: &Option<OwnedFd> = input;
        if let Some(fd) = channel.as_ref().map(AsRawFd::as_raw_fd) {
            // The one intended exec that gets the channel (C1): it is fd 3 in rtx-control.
            command.arg("--input-fd").arg("3");
            // SAFETY: dup2 and fcntl only, between fork and exec.
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child = command.spawn()?;
        let mut to_helper = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("no stdin"))?;
        let from_helper = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("no stdout"))?;
        let daemon = UnixStream::from(ours);
        // Helper → daemon, as it is. A job send that failed (a full channel) may have dropped a
        // key-up: the job lets go of everything (Addendum 6).
        let mut to_daemon = daemon.try_clone()?;
        let input_for_answers = input.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(from_helper).lines().map_while(Result::ok) {
                if line.contains("\"input-unavailable\"") {
                    release(&input_for_answers);
                }
                if writeln!(to_daemon, "{line}").is_err() {
                    break;
                }
            }
        });
        // Daemon → helper, only what this session allows (M5).
        std::thread::spawn(move || {
            let mut answers = daemon.try_clone().ok();
            for line in BufReader::new(daemon).lines().map_while(Result::ok) {
                let request: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                let op = request
                    .get("op")
                    .and_then(|op| op.as_str())
                    .unwrap_or_default();
                match policy::bridge_allows(session, op) {
                    Ok(()) => {
                        if writeln!(to_helper, "{line}").is_err() {
                            break;
                        }
                    }
                    Err(code) => {
                        let refusal = serde_json::json!({
                            "id": request.get("id"),
                            "ok": false,
                            "code": code,
                            "error": "Not available in this session",
                        });
                        if let Some(answers) = answers.as_mut() {
                            let _ = writeln!(answers, "{refusal}");
                        }
                    }
                }
            }
        });
        Ok((Helper { child }, theirs))
    }

    fn ended(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_some()
    }

    fn end(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
