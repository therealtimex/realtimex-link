//! Live check that display screenshots keep a window out (realtimex-ai-app#3638), on macOS.
//! Shows test windows for a few seconds and needs Screen Recording for the app running the
//! tests: `cargo test -p rtx-screens --test exclusion_live -- --ignored --nocapture`.
#![cfg(target_os = "macos")]

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};

use objc2_core_foundation::{CFData, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
};
use objc2_image_io::CGImageSource;
use rtx_screens::{
    capture_display_on_with_options, capture_window_with_options, validate_exclusions,
    CaptureOptions, ExcludedWindow, ExclusionError, Shot,
};
use serde_json::Value;

/// The fixture process (tests/exclusion-fixture.swift) and what it printed; ended on drop.
struct Fixture {
    child: Child,
    info: Value,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Fixture {
    fn start() -> Fixture {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/exclusion-fixture.swift");
        let binary = Path::new(env!("CARGO_TARGET_TMPDIR")).join("exclusion-fixture");
        let built = Command::new("xcrun")
            .arg("swiftc")
            .arg("-O")
            .arg("-o")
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
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let info = serde_json::from_str(&line).expect("the fixture's JSON line");
        Fixture { child, info }
    }

    fn number(&self, key: &str) -> f64 {
        self.info[key].as_f64().unwrap_or_else(|| panic!("{key}"))
    }

    fn id(&self, key: &str) -> u32 {
        self.number(key) as u32
    }

    fn pid(&self) -> i32 {
        self.number("pid") as i32
    }

    fn window(&self, key: &str) -> ExcludedWindow {
        ExcludedWindow::MacWindow {
            window_id: self.id(key),
            pid: self.pid(),
        }
    }

    /// A frame in global top-left points.
    fn rect(&self, key: &str) -> [f64; 4] {
        let v: Vec<f64> = self.info[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_f64().unwrap())
            .collect();
        [v[0], v[1], v[2], v[3]]
    }
}

/// A shot's JPEG decoded to packed BGRA in device RGB.
struct Pixels {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

fn decode(shot: &Shot) -> Pixels {
    let jpeg = CFData::from_bytes(&shot.jpeg);
    let source = unsafe { CGImageSource::with_data(&jpeg, None) }.expect("JPEG source");
    let image = unsafe { source.image_at_index(0, None) }.expect("JPEG image");
    let (width, height) = (CGImage::width(Some(&image)), CGImage::height(Some(&image)));
    let mut data = vec![0u8; width * height * 4];
    let space = CGColorSpace::new_device_rgb().unwrap();
    let bgra = CGImageAlphaInfo::NoneSkipFirst.0 | CGImageByteOrderInfo::Order32Little.0;
    let ctx = unsafe {
        CGBitmapContextCreate(
            data.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            bgra,
        )
    }
    .unwrap();
    let all = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(width as f64, height as f64),
    );
    CGContext::draw_image(Some(&ctx), all, Some(&image));
    drop(ctx);
    Pixels {
        width,
        height,
        data,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Colour {
    Magenta,
    Cyan,
    Green,
    Yellow,
    Other,
}

fn classify([b, g, r]: [u8; 3]) -> Colour {
    let (r, g, b) = (r as i32, g as i32, b as i32);
    if r > 170 && b > 170 && g < 110 {
        Colour::Magenta
    } else if g > 170 && b > 170 && r < 110 {
        Colour::Cyan
    } else if r > 170 && g > 150 && b < 110 {
        Colour::Yellow
    } else if g > 90 && r < 110 && b < 110 {
        Colour::Green
    } else {
        Colour::Other
    }
}

impl Pixels {
    /// The mean colour of a 5x5 block around (x, y) in points.
    fn at(&self, scale: f64, x: f64, y: f64) -> [u8; 3] {
        let (cx, cy) = ((x * scale) as usize, (y * scale) as usize);
        let mut sum = [0u32; 3];
        for py in cy - 2..=cy + 2 {
            for px in cx - 2..=cx + 2 {
                let at = (py.min(self.height - 1) * self.width + px.min(self.width - 1)) * 4;
                for (total, &value) in sum.iter_mut().zip(&self.data[at..at + 3]) {
                    *total += value as u32;
                }
            }
        }
        sum.map(|s| (s / 25) as u8)
    }

    /// The share of pixels of `colour` in `rect` (points), inset by `inset` points.
    fn share(&self, scale: f64, [x, y, w, h]: [f64; 4], inset: f64, colour: Colour) -> f64 {
        let (x0, y0) = (
            ((x + inset) * scale) as usize,
            ((y + inset) * scale) as usize,
        );
        let (x1, y1) = (
            ((x + w - inset) * scale) as usize,
            ((y + h - inset) * scale) as usize,
        );
        let (mut hits, mut all) = (0usize, 0usize);
        for py in (y0..y1.min(self.height)).step_by(2) {
            for px in (x0..x1.min(self.width)).step_by(2) {
                let at = (py * self.width + px) * 4;
                let pixel = [self.data[at], self.data[at + 1], self.data[at + 2]];
                all += 1;
                hits += (classify(pixel) == colour) as usize;
            }
        }
        hits as f64 / all.max(1) as f64
    }
}

/// The checker squares of the scene whose centres lie in `area` (points, inset 10): their
/// centres and the colour the scene draws there (green where row + column is even, rows counted
/// from the bottom as AppKit draws them).
fn squares(scene: [f64; 4], square: f64, area: [f64; 4]) -> Vec<(f64, f64, Colour)> {
    let [sx, sy, sw, sh] = scene;
    let [ax, ay, aw, ah] = area;
    let mut out = vec![];
    for row in 0..(sh / square) as usize {
        for col in 0..(sw / square) as usize {
            let x = sx + (col as f64 + 0.5) * square;
            let y = sy + sh - (row as f64 + 0.5) * square;
            if x > ax + 10.0 && x < ax + aw - 10.0 && y > ay + 10.0 && y < ay + ah - 10.0 {
                let colour = if (row + col) % 2 == 0 {
                    Colour::Green
                } else {
                    Colour::Yellow
                };
                out.push((x, y, colour));
            }
        }
    }
    out
}

/// The share of `squares` that show the scene's colour.
fn pattern_kept(pixels: &Pixels, scale: f64, squares: &[(f64, f64, Colour)]) -> f64 {
    let kept = squares
        .iter()
        .filter(|&&(x, y, colour)| classify(pixels.at(scale, x, y)) == colour)
        .count();
    kept as f64 / squares.len().max(1) as f64
}

fn exclusion_error(result: anyhow::Result<impl Sized>) -> Option<ExclusionError> {
    result.err().and_then(|e| e.downcast().ok())
}

#[test]
#[ignore]
fn live_exclusion_keeps_a_window_out_of_display_shots() {
    rtx_screens::macos::set_text_recognition(false);
    let fixture = Fixture::start();
    println!("fixture: {}", fixture.info);
    let (scene, overlay) = (fixture.rect("sceneFrame"), fixture.rect("overlayFrame"));
    let square = fixture.number("square");
    let screen_width = fixture.info["screen"][0].as_f64().unwrap();

    // Without exclusions: the overlay's colour where it is.
    let plain = capture_display_on_with_options(None, 100_000, &CaptureOptions::default())
        .expect("a display shot (needs Screen Recording)");
    let scale = plain.width as f64 / screen_width;
    let plain_pixels = decode(&plain);
    let under = squares(scene, square, overlay);
    let beside = squares(scene, square, [scene[0], scene[1], 180.0, 120.0]);
    let plain_magenta = plain_pixels.share(scale, overlay, 6.0, Colour::Magenta);
    println!(
        "no exclusions: {}x{} px (scale {scale}); overlay area magenta {:.3}; scene squares beside it kept {:.2}",
        plain.width,
        plain.height,
        plain_magenta,
        pattern_kept(&plain_pixels, scale, &beside)
    );
    let protected = plain_pixels.share(scale, fixture.rect("protectedFrame"), 6.0, Colour::Cyan);
    println!(
        "sharingType none window (cyan) share in the plain shot: {protected:.3} (reported only)"
    );
    assert!(plain_magenta > 0.9, "the overlay is not in the plain shot");
    assert!(pattern_kept(&plain_pixels, scale, &beside) > 0.9);

    // Excluded: no magenta, and the scene's squares where the overlay is.
    let options = CaptureOptions::excluding([fixture.window("overlay")]);
    validate_exclusions(&options).expect("the overlay resolves");
    let shot = capture_display_on_with_options(None, 100_000, &options).expect("excluding shot");
    let pixels = decode(&shot);
    let magenta = pixels.share(scale, overlay, 0.0, Colour::Magenta);
    let kept = pattern_kept(&pixels, scale, &under);
    println!(
        "overlay excluded: overlay area magenta {magenta:.4}; {} scene squares under it, pattern kept {kept:.2}; beside {:.2}",
        under.len(),
        pattern_kept(&pixels, scale, &beside)
    );
    assert!(magenta < 0.01, "the overlay is in the excluding shot");
    assert!(under.len() >= 6, "too few squares under the overlay");
    assert!(kept > 0.9, "the scene under the overlay was not kept");
    assert!(pattern_kept(&pixels, scale, &beside) > 0.9);

    // Identity checks against the live window list.
    let pid = fixture.pid();
    let wrong_owner = ExcludedWindow::MacWindow {
        window_id: fixture.id("overlay"),
        pid: pid + 1,
    };
    let mismatch = exclusion_error(validate_exclusions(&CaptureOptions::excluding([
        wrong_owner.clone(),
    ])));
    println!("overlay with another pid: {mismatch:?}");
    assert_eq!(
        mismatch,
        Some(ExclusionError::Stale {
            window: wrong_owner.clone(),
            reason: "owner-mismatch"
        })
    );
    assert_eq!(
        exclusion_error(capture_display_on_with_options(
            None,
            100_000,
            &CaptureOptions::excluding([wrong_owner.clone()])
        )),
        mismatch,
        "a stale identity must not be captured"
    );
    let unknown = ExcludedWindow::MacWindow {
        window_id: u32::MAX - 1,
        pid,
    };
    assert_eq!(
        exclusion_error(validate_exclusions(&CaptureOptions::excluding([
            unknown.clone()
        ]))),
        Some(ExclusionError::Stale {
            window: unknown,
            reason: "not-listed"
        })
    );
    assert_eq!(
        exclusion_error(capture_window_with_options(
            fixture.id("overlay"),
            1000,
            &options
        )),
        Some(ExclusionError::TargetExcluded)
    );

    // Hidden windows: listed with onScreenWindowsOnly:false? Reported, never captured shown.
    let (listed, _) = rtx_screens::macos::shareable_content_fresh().expect("window list");
    for key in ["hiddenNever", "hiddenOrderedOut"] {
        let id = fixture.id(key);
        let found = listed.iter().find(|w| unsafe { w.windowID() } == id);
        let validated = validate_exclusions(&CaptureOptions::excluding([fixture.window(key)]));
        println!(
            "{key} (window {id}, AppKit visible {}): listed {}, on screen {:?}; validate: {:?}",
            fixture.info[format!("{key}Visible")],
            found.is_some(),
            found.map(|w| unsafe { w.isOnScreen() }),
            validated.as_ref().map_err(|e| e.to_string()),
        );
        if validated.is_ok() {
            let hidden = CaptureOptions::excluding([fixture.window(key)]);
            let shot = capture_display_on_with_options(None, 100_000, &hidden).unwrap();
            let red = decode(&shot);
            println!(
                "  display shot excluding it: {}x{} px, overlay still there {:.3}",
                shot.width,
                shot.height,
                red.share(scale, overlay, 6.0, Colour::Magenta)
            );
        }
    }

    // The scene window alone, with the overlay excluded: the single-window filter's picture.
    match capture_window_with_options(fixture.id("scene"), 100_000, &options) {
        Ok(window) => {
            let px = decode(&window);
            let local = [0.0, 0.0, scene[2], scene[3]];
            let w_scale = window.width as f64 / scene[2];
            let area = [
                overlay[0] - scene[0],
                overlay[1] - scene[1],
                overlay[2],
                overlay[3],
            ];
            let under_local = squares(local, square, area);
            println!(
                "scene window shot: {}x{} px; magenta under the overlay {:.4}; pattern kept {:.2}",
                window.width,
                window.height,
                px.share(w_scale, area, 0.0, Colour::Magenta),
                pattern_kept(&px, w_scale, &under_local)
            );
        }
        Err(e) => println!("scene window shot failed: {e:#}"),
    }
}
