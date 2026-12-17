//! Window and display screenshots, shared by RealTimeX's recorder (`rtx-capture`) and Remote
//! Control (`rtx-control`, #2665). Capture only: nothing here posts input, reads keyboard state or
//! uses the clipboard, and this package's dependencies must not either (RealTimeX's no-keyboard
//! check scans this package with the recorder).

pub mod display;
/// Windows kept out of screenshots (realtimex-ai-app#3638).
pub mod exclusion;
pub mod image;
pub mod text;
pub mod window;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
pub use display::{find_display, sort_displays, DisplayInfo, DisplayNotFound, DisplayUnavailable};
pub use exclusion::{CaptureOptions, ExcludedWindow, ExclusionError, ExclusionSupport};
pub use window::WindowInfo;

/// One window screenshot, ready to keep or drop.
pub struct Shot {
    pub jpeg: Vec<u8>,
    /// THUMB_WIDTH x THUMB_HEIGHT grayscale, for change detection.
    pub thumb: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub title: String,
    /// Text recognized on-device (empty where OCR is not available).
    pub text: Vec<crate::text::TextLine>,
}

/// One live-view video frame: packed BGRA (stride `width * 4`), already scaled.
#[derive(Clone)]
pub struct Frame {
    /// Packed BGRA rows; shared, so handing the newest frame to several live views copies nothing.
    pub data: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    /// The picture's identity from [`next_frame_seq`]: the same number means the very same
    /// picture, so an encoder can skip a repeat. 0: not numbered (every frame counts as new).
    pub seq: u64,
}

static NEXT_FRAME_SEQ: AtomicU64 = AtomicU64::new(1);

/// A number for a new picture, unique in this process across capture sources and their restarts,
/// so a restarted source can never repeat a number an encoder has already seen (#2683).
pub fn next_frame_seq() -> u64 {
    NEXT_FRAME_SEQ.fetch_add(1, Ordering::Relaxed)
}

impl Frame {
    /// `img` scaled down to at most `max_width` pixels wide, with even sides (the 4:2:0 encoder
    /// needs them). macOS scales in ScreenCaptureKit where that works (macos_stream.rs).
    pub fn scaled(img: &crate::image::Bgra, max_width: u32) -> Frame {
        let (w, h) = crate::image::fit_width(img.width, img.height, max_width as usize);
        let (w, h) = ((w & !1).max(2), (h & !1).max(2));
        Frame {
            data: crate::image::scale_bgra(img, w, h).into(),
            width: w as u32,
            height: h as u32,
            seq: 0,
        }
    }

    /// This picture at most `max_width` wide, with its number: itself when it already fits.
    pub fn fitted(self, max_width: u32) -> Frame {
        if self.width <= max_width && self.width % 2 == 0 && self.height % 2 == 0 {
            return self;
        }
        let img = crate::image::Bgra {
            width: self.width as usize,
            height: self.height as usize,
            stride: self.width as usize * 4,
            data: &self.data,
        };
        Frame { seq: self.seq, ..Frame::scaled(&img, max_width) }
    }

    /// Whether the picture is black but for a few stray pixels.
    pub fn is_black(&self) -> bool {
        let stray = self.width as usize * self.height as usize / 1000;
        let mut lit = self.data.as_chunks::<4>().0.iter().filter(|p| p[..3].iter().any(|&c| c > 8));
        lit.nth(stray).is_none()
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;

    fn frame(width: u32, height: u32, fill: u8) -> Frame {
        Frame { data: vec![fill; (width * height * 4) as usize].into(), width, height, seq: 7 }
    }

    #[test]
    fn a_fitted_frame_keeps_its_number_and_has_even_sides() {
        let small = frame(100, 60, 90).fitted(41);
        assert_eq!((small.width, small.height, small.seq), (40, 24, 7));
        assert_eq!(small.data.len(), 40 * 24 * 4);
        assert_eq!(small.data[0], 90);
        let same = frame(100, 60, 90);
        assert!(Arc::ptr_eq(&same.clone().fitted(100).data, &same.data));
        assert_eq!(frame(101, 61, 90).fitted(200).width, 100);
    }

    #[test]
    fn a_black_frame_may_have_a_few_stray_pixels() {
        assert!(frame(100, 100, 0).is_black());
        assert!(!frame(100, 100, 40).is_black());
        let mut data = vec![0u8; 100 * 100 * 4];
        data[..9 * 4].fill(255);
        assert!(Frame { data: data.clone().into(), ..frame(100, 100, 0) }.is_black());
        data[..50 * 4].fill(255);
        assert!(!Frame { data: data.into(), ..frame(100, 100, 0) }.is_black());
    }
}

/// One native capture request at a time (#2737); used by the macOS backend, tested everywhere.
pub mod gate;
pub use gate::{Busy, Cancelled, TimedOut};

/// ScreenCaptureKit (window and display screenshots, Vision OCR).
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
mod macos_stream;
/// The lock screen's picture (realtimex-link#18).
#[cfg(target_os = "macos")]
pub mod macos_locked_stream;
/// Process snapshots, to name a window's app.
#[cfg(windows)]
pub mod procs;
/// PrintWindow/BitBlt screenshots and Windows.Media.Ocr.
#[cfg(windows)]
pub mod win;
#[cfg(windows)]
mod win_dupl;
/// X11 window list and screenshots (XWayland apps too).
#[cfg(target_os = "linux")]
pub mod x11;

#[cfg(target_os = "macos")]
pub use macos::{
    capture_display, capture_display_frame, capture_display_frame_on, capture_display_on,
    displays, init_window_server,
};

/// Screenshots that keep a caller's windows out (realtimex-ai-app#3638): still shots only; the
/// live view's frames never take part.
#[cfg(target_os = "macos")]
pub use macos::{
    capture_display_on_with_options, capture_window_with_options, exclusion_support,
    validate_exclusions,
};
#[cfg(windows)]
pub use win::{
    capture_display_on_with_options, capture_window_with_options, exclusion_support,
    validate_exclusions,
};
#[cfg(target_os = "linux")]
pub use x11::{
    capture_display_on_with_options, capture_window_with_options, exclusion_support,
    validate_exclusions,
};

/// A native capture request this process gave up on that has not answered for so long that it
/// never will, and how long it has been outstanding. While there is one, this process's
/// screenshots are refused; only ending the process frees them.
#[cfg(target_os = "macos")]
pub use macos::stalled_request;

/// Never on other platforms: their captures do not go through the gate.
#[cfg(not(target_os = "macos"))]
pub fn stalled_request() -> Option<(&'static str, std::time::Duration)> {
    None
}

#[cfg(target_os = "linux")]
pub use x11::{
    capture_display, capture_display_frame, capture_display_frame_on, capture_display_on,
    displays,
};

/// Physical-pixel coordinates on Windows; nothing to prepare on Linux.
#[cfg(not(target_os = "macos"))]
pub fn init_window_server() {
    #[cfg(windows)]
    win::init();
}

#[cfg(windows)]
pub use win::{
    capture_display, capture_display_frame, capture_display_frame_on, capture_display_on,
    displays,
};

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn capture_display(_max_width: u32) -> anyhow::Result<Shot> {
    anyhow::bail!("display screenshots are not supported on this platform yet")
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn capture_display_frame(_max_width: u32) -> anyhow::Result<Frame> {
    anyhow::bail!("display screenshots are not supported on this platform yet")
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn capture_display_on(_display: Option<&str>, max_width: u32) -> anyhow::Result<Shot> {
    capture_display(max_width)
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn capture_display_frame_on(_display: Option<&str>, max_width: u32) -> anyhow::Result<Frame> {
    capture_display_frame(max_width)
}

/// No display list on other platforms: callers treat that as the primary alone.
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn displays() -> anyhow::Result<Vec<DisplayInfo>> {
    Ok(Vec::new())
}

/// No window can be kept out on other platforms.
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn exclusion_support() -> ExclusionSupport {
    exclusion::NO_SUPPORT
}

/// Only an empty set is valid on other platforms.
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn validate_exclusions(options: &CaptureOptions) -> anyhow::Result<()> {
    Ok(exclusion::unsupported(options)?)
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn capture_display_on_with_options(
    display: Option<&str>,
    max_width: u32,
    options: &CaptureOptions,
) -> anyhow::Result<Shot> {
    exclusion::unsupported(options)?;
    capture_display_on(display, max_width)
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn capture_window_with_options(
    _id: u32,
    _max_width: u32,
    options: &CaptureOptions,
) -> anyhow::Result<Shot> {
    exclusion::unsupported(options)?;
    anyhow::bail!("window screenshots are not supported on this platform yet")
}
