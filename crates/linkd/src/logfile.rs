//! linkd's own log file (realtimex-link#17). Started by `rtx-link --background`, linkd's stdout and
//! stderr are /dev/null, and its helpers' stderr went there too: a hang left nothing to read.
//! Every line now also goes to a file, with the time (UTC), rotated by size.
//!
//! Where: Linux and Windows `<data dir>/linkd.log`; macOS `~/Library/Logs/RealTimeX Link/linkd.log`
//! for the standard instance (next to session.log), `<data dir>/linkd.log` for another.
//! At MAX_BYTES the file becomes `linkd.log.1`, the older ones `.2` and `.3`.
//!
//! Never written here: SDP, tokens, clipboard contents, typed text, transferred file names.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const FILE_NAME: &str = "linkd.log";
/// The size a log file rolls over at.
pub const MAX_BYTES: u64 = 5 * 1024 * 1024;
/// How many rolled files are kept (`.1` to `.3`).
pub const KEEP: u32 = 3;

struct Sink {
    path: PathBuf,
    file: File,
    written: u64,
    max_bytes: u64,
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Write `text` (one or more lines) with the time to stderr and, once open, to the file.
#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {
        $crate::logfile::line(&format!($($arg)*))
    };
}

/// The log file for `data_dir`.
pub fn path_for(data_dir: &Path, standard: bool) -> PathBuf {
    #[cfg(target_os = "macos")]
    if standard {
        let home = crate::paths::home_dir();
        if !home.is_empty() {
            return PathBuf::from(home)
                .join("Library/Logs/RealTimeX Link")
                .join(FILE_NAME);
        }
    }
    let _ = standard;
    data_dir.join(FILE_NAME)
}

/// Start writing to `path` (its folder made when missing). Lines before this went to stderr only.
pub fn open(path: &Path) -> std::io::Result<()> {
    open_with(path, MAX_BYTES)
}

fn open_with(path: &Path, max_bytes: u64) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = open_file(path)?;
    let written = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let mut sink = Sink {
        path: path.to_path_buf(),
        file,
        written,
        max_bytes,
    };
    if sink.written >= max_bytes {
        sink.rotate();
    }
    *SINK.lock().unwrap_or_else(|p| p.into_inner()) = Some(sink);
    Ok(())
}

/// Append-only, 0600, never through a symlink (Unix).
fn open_file(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

impl Sink {
    fn write(&mut self, text: &str) {
        if self.written + text.len() as u64 > self.max_bytes && self.written > 0 {
            self.rotate();
        }
        if self.file.write_all(text.as_bytes()).is_ok() {
            self.written += text.len() as u64;
        }
    }

    /// linkd.log → .1 → .2 → .3 (the oldest dropped), then a new linkd.log.
    fn rotate(&mut self) {
        let numbered = |n: u32| {
            let mut name = self.path.as_os_str().to_owned();
            name.push(format!(".{n}"));
            PathBuf::from(name)
        };
        let _ = std::fs::remove_file(numbered(KEEP));
        for n in (1..KEEP).rev() {
            let _ = std::fs::rename(numbered(n), numbered(n + 1));
        }
        let _ = std::fs::rename(&self.path, numbered(1));
        if let Ok(file) = open_file(&self.path) {
            self.file = file;
            self.written = 0;
        }
    }
}

fn stamp() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// One entry: to stderr as it is, to the file with the time in front of each line.
pub fn line(text: &str) {
    eprintln!("{text}");
    to_file(text);
}

fn to_file(text: &str) {
    let mut sink = SINK.lock().unwrap_or_else(|p| p.into_inner());
    let Some(sink) = sink.as_mut() else { return };
    let stamp = stamp();
    let mut entry = String::with_capacity(text.len() + 32);
    for line in text.lines() {
        entry.push_str(&stamp);
        entry.push(' ');
        entry.push_str(line);
        entry.push('\n');
    }
    sink.write(&entry);
}

/// A panic goes to the file too (the default hook still prints it to stderr).
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        to_file(&format!("panic: {info}"));
        previous(info);
    }));
}

/// How this daemon was started, from `--launched-by` (each starter passes its own), else
/// `unknown`. Only a short word is kept, so the log line can't be forged through it.
pub fn launched_by(given: Option<&str>) -> String {
    match given {
        Some(mode)
            if !mode.is_empty()
                && mode.len() <= 32
                && mode.chars().all(|c| c.is_ascii_lowercase() || c == '-') =>
        {
            mode.to_string()
        }
        _ => "unknown".to_string(),
    }
}

/// The name of process `pid` (the parent, for the start line), or "?".
pub fn process_name(pid: u32) -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(name) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
            return name.trim().to_string();
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut buffer = [0u8; 256];
        // SAFETY: proc_name writes at most `buffer.len()` bytes into the buffer.
        let length =
            unsafe { libc::proc_name(pid as i32, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
        if length > 0 {
            return String::from_utf8_lossy(&buffer[..length as usize]).into_owned();
        }
    }
    let _ = pid;
    "?".to_string()
}

/// The parent's pid (0 where it isn't known).
pub fn parent_pid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: getppid has no preconditions.
        unsafe { libc::getppid() as u32 }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test owns the process-wide sink: rotation, the time stamp and the panic hook.
    #[test]
    fn writes_stamped_lines_and_rotates_keeping_three() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        open_with(&path, 200).unwrap();
        line("first\nsecond");
        // Other tests may log meanwhile: look for these lines, not at the whole file.
        let text = std::fs::read_to_string(&path).unwrap();
        let first = text.lines().find(|l| l.ends_with(" first")).expect(&text);
        assert!(
            first.starts_with("20") && first.ends_with("Z first"),
            "{text}"
        );
        assert!(text.lines().any(|l| l.ends_with("Z second")), "{text}");
        for n in 0..40 {
            line(&format!("entry {n:02} {}", "x".repeat(40)));
        }
        let numbered = |n: u32| dir.path().join(format!("{FILE_NAME}.{n}"));
        assert!(numbered(1).is_file());
        assert!(numbered(2).is_file());
        assert!(numbered(3).is_file());
        assert!(!numbered(4).exists());
        for file in [path.clone(), numbered(1), numbered(2), numbered(3)] {
            assert!(
                std::fs::metadata(&file).unwrap().len() <= 200,
                "{}",
                file.display()
            );
        }
        assert!(std::fs::read_to_string(&path).unwrap().contains("entry 39"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        install_panic_hook();
        let _ = std::panic::catch_unwind(|| panic!("boom in a test"));
        assert!(std::fs::read_to_string(&path).unwrap().contains("panic: "));
        *SINK.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let _ = std::panic::take_hook();
    }

    #[cfg(unix)]
    #[test]
    fn never_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "").unwrap();
        let link = dir.path().join(FILE_NAME);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(open_file(&link).is_err());
    }

    #[test]
    fn launched_by_is_a_short_word_or_unknown() {
        assert_eq!(launched_by(Some("link-background")), "link-background");
        assert_eq!(launched_by(Some("launchd")), "launchd");
        assert_eq!(launched_by(None), "unknown");
        assert_eq!(launched_by(Some("")), "unknown");
        assert_eq!(launched_by(Some("x\nforged line")), "unknown");
        assert_eq!(launched_by(Some(&"a".repeat(33))), "unknown");
    }
}
