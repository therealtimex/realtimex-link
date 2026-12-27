//! Live check of a window's picture with and without the windows attached to it
//! (realtimex-ai-app#4082), on macOS 14.2 or later. Shows made-up windows for a few seconds and
//! needs Screen Recording for the app running the tests:
//! `cargo test -p rtx-screens --test attached_live -- --ignored --nocapture`.
#![cfg(target_os = "macos")]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::AtomicBool;

use rtx_screens::macos::{
    attached_windows_supported, capture_listed_window, capture_listed_window_picture,
    init_window_server, set_text_recognition, WindowPicture,
};
use serde_json::Value;

/// tests/attached-fixture.swift; ended on drop.
struct Fixture {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Fixture {
    fn start() -> Fixture {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/attached-fixture.swift");
        let binary = Path::new(env!("CARGO_TARGET_TMPDIR")).join("attached-fixture");
        let built = Command::new("xcrun")
            .args(["swiftc", "-O", "-o"])
            .arg(&binary)
            .arg(&source)
            .status()
            .expect("xcrun swiftc");
        assert!(built.success(), "the fixture did not compile");
        let mut child = Command::new(&binary)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the fixture starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Fixture {
            child,
            stdin,
            stdout,
        }
    }

    fn report(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("the fixture's JSON line")
    }
}

fn frame(info: &Value, key: &str) -> [f64; 4] {
    std::array::from_fn(|i| info[key][i].as_f64().unwrap())
}

/// The rectangle around both.
fn around(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    let (x, y) = (a[0].min(b[0]), a[1].min(b[1]));
    let right = (a[0] + a[2]).max(b[0] + b[2]);
    let bottom = (a[1] + a[3]).max(b[1] + b[3]);
    [x, y, right - x, bottom - y]
}

/// White, red, green and half-clear pixels.
fn count(p: &WindowPicture) -> [usize; 4] {
    let mut n = [0; 4];
    for p in p.bgra().unwrap().as_chunks::<4>().0 {
        match (p[0] > 200, p[1] > 200, p[2] > 200, p[3]) {
            (true, true, true, 255) => n[0] += 1,
            (false, false, true, 255) => n[1] += 1,
            (_, true, false, 255) => n[2] += 1,
            (.., 1..=254) => n[3] += 1,
            _ => {}
        }
    }
    n
}

#[test]
#[ignore = "shows windows and needs Screen Recording"]
fn a_window_with_and_without_what_is_attached_to_it() {
    init_window_server();
    set_text_recognition(false);
    assert!(attached_windows_supported());
    let mut fixture = Fixture::start();
    let stop = AtomicBool::new(false);
    for place in ["out at the right and bottom", "out at the left and top"] {
        let info = fixture.report();
        let (id, pid) = (
            info["main"].as_u64().unwrap() as u32,
            info["pid"].as_i64().unwrap() as i32,
        );
        let main = frame(&info, "mainFrame");
        let all = around(main, frame(&info, "childFrame"));
        let picture = |canvas, attached| {
            capture_listed_window_picture(id, pid, main, canvas, attached, &stop).unwrap()
        };

        let alone = picture((main[2], main[3]), false);
        let scale = alone.scale();
        let pixels = |points: f64| (points * scale).round() as usize;
        println!("{place}: scale {scale}, alone {:?}", count(&alone));
        assert_eq!(
            (alone.width(), alone.height()),
            (pixels(main[2]), pixels(main[3]))
        );
        let [white, red, green, _] = count(&alone);
        assert_eq!((red, green), (0, 0), "{place}: the window alone");
        assert!(white > alone.width() * alone.height() * 98 / 100);

        // Larger than needed: the rest stays clear and is cut off.
        let with = picture((all[2] + 50.0, all[3] + 70.0), true);
        println!("{place}: with {:?}", count(&with));
        let [_, red, green, _] = count(&with);
        assert_eq!(green, 0, "{place}: a window nobody attached");
        assert!(red > pixels(300.0) * pixels(200.0) * 98 / 100, "{place}");
        let shot = with.into_shot("", main[2], 1920, 3840).unwrap();
        println!("{place}: {}x{} of {all:?}", shot.width, shot.height);
        assert_eq!(
            (shot.width as usize, shot.height as usize),
            (pixels(all[2]), pixels(all[3])),
            "{place}: not cut to what is there, or the window isn't its own size"
        );

        // What the ordinary screenshot does, and has always done: the attached window is in it.
        let usual = capture_listed_window(id, pid, main, "", 1920, &stop).unwrap();
        assert_eq!(usual.width as usize, pixels(main[2]));
        if let Some(dir) = std::env::var_os("ATTACHED_LIVE_OUT") {
            let name = place.replace(' ', "-");
            let dir = Path::new(&dir);
            std::fs::write(dir.join(format!("{name}-new.jpg")), &shot.jpeg).unwrap();
            std::fs::write(dir.join(format!("{name}-usual.jpg")), &usual.jpeg).unwrap();
        }
        fixture.stdin.write_all(b"left\n").unwrap();
    }
    set_text_recognition(true);
}
