//! Window screenshots through ScreenCaptureKit's single-window filter: the window's own content
//! and, from macOS 14.2, what is attached to it (sheets, menus, popovers, child windows:
//! `includeChildWindows` is on by default), even when other windows cover it (verified in the #2453 spike; a display crop would show
//! whatever covers the window). Needs the Screen Recording permission of the launching app.
//!
//! Every screenshot is also read with Vision's on-device text recognition (`core::window_text`
//! decides what the text means): it tells when the user presents, which makes the window useless,
//! and then the display is shot instead.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::image::{thumbnail_bgra, Bgra};
use crate::text::TextLine;
use crate::window::WindowInfo;
use anyhow::{anyhow, bail, Context, Result};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, sel, AllocAnyThread};
use objc2_core_foundation::{
    CFDictionary, CFMutableData, CFRetained, CFString, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGImageByteOrderInfo, CGInterpolationQuality, CGMainDisplayID,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSString};
use objc2_image_io::{kCGImageDestinationLossyCompressionQuality, CGImageDestination};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCWindow,
};
use objc2_vision::{
    VNImageOption, VNImageRequestHandler, VNRecognizeTextRequest, VNRequest,
    VNRequestTextRecognitionLevel,
};

use crate::exclusion::{self, encode_admitted, CaptureOptions, ExclusionSupport};
use crate::gate::{Busy, Cancelled, Completion, Gate, OpStats, TimedOut};
use crate::{DisplayInfo, DisplayNotFound, Shot};

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

/// A ScreenCaptureKit request that hasn't answered by then has stalled. In a 2-hour Zoom meeting
/// (dogfood run 7), 9% of requests at a 5 s interval never answered within 10 s while the others
/// took about 0.1 s; a shorter wait loses less of the next interval. The request itself is not
/// cancelled, so [`GATE`] keeps it from being followed by more (#2737).
const TIMEOUT: Duration = Duration::from_secs(5);
/// One window list or screenshot request at a time in this process (see [`crate::gate`]).
static GATE: Gate = Gate::new(TIMEOUT);
/// A request its caller gave up on that still has not answered after this long has most likely
/// lost its callback: it will never answer, and every screenshot of this process is refused
/// until the process ends (see [`stalled_request`]). Six budgets, so a request that is only very
/// late still gets the chance to answer.
pub const STALLED_AFTER: Duration = Duration::from_secs(6 * TIMEOUT.as_secs());
/// A window list this recent is reused by the screenshot that follows it, so a tick asks
/// ScreenCaptureKit twice (list, capture) instead of three times.
const REUSE_LIST: Duration = Duration::from_secs(2);
const JPEG_QUALITY: f64 = 0.75;

/// Window-filter capture asserts in CoreGraphics (`CGS_REQUIRE_INIT`) unless AppKit has a
/// window-server connection. Call once, on the main thread, before taking screenshots.
pub fn init_window_server() {
    if let Some(class) = AnyClass::get(c"NSApplication") {
        let app: *mut AnyObject = unsafe { msg_send![class, sharedApplication] };
        // The helpers sit in RealTimeX.AI.app/Contents/MacOS, so AppKit takes them for the app
        // itself and gives them a second Dock icon (#2747): they are accessories, without one.
        const ACCESSORY: isize = 1; // NSApplicationActivationPolicyAccessory
        if !app.is_null() {
            let _: bool = unsafe { msg_send![app, setActivationPolicy: ACCESSORY] };
        }
    }
}

/// SCWindow and SCDisplay objects are immutable descriptions; moving them across threads is fine.
#[derive(Clone)]
struct SendContent(Vec<Retained<SCWindow>>, Vec<Retained<SCDisplay>>);
unsafe impl Send for SendContent {}

static LAST_LIST: Mutex<Option<(Instant, SendContent)>> = Mutex::new(None);

/// The last window list if it is recent enough, else a new one.
fn recent_content() -> Result<SendContent> {
    if let Some((at, content)) = LAST_LIST.lock().unwrap().as_ref() {
        if at.elapsed() < REUSE_LIST {
            return Ok(content.clone());
        }
    }
    shareable_content()
}

fn error_text(err: *mut NSError) -> String {
    unsafe { err.as_ref() }
        .map(|e| e.localizedDescription().to_string())
        .unwrap_or_else(|| "unknown error".into())
}

/// SCScreenshotManager exists from macOS 14; ScreenCaptureKit itself is weak-linked (build.rs).
pub fn supported() -> bool {
    AnyClass::get(c"SCScreenshotManager").is_some()
}

/// Shareable windows and displays.
pub type Content = (Vec<Retained<SCWindow>>, Vec<Retained<SCDisplay>>);

/// A fresh list of shareable windows and displays (window video binds to the answer, so no reuse).
pub fn shareable_content_fresh() -> Result<Content> {
    let c = shareable_content()?;
    Ok((c.0, c.1))
}

fn shareable_windows() -> Result<Vec<Retained<SCWindow>>> {
    Ok(shareable_content()?.0)
}

fn shareable_content() -> Result<SendContent> {
    shareable_content_until(None)
}

/// A fresh window list; `stop` ends the wait early. A late answer is dropped, so it never
/// replaces a newer list.
fn shareable_content_until(stop: Option<&AtomicBool>) -> Result<SendContent> {
    if !supported() {
        bail!("window screenshots need macOS 14 or later");
    }
    let answer = GATE.run(
        "listing windows",
        stop,
        |done: Completion<Result<SendContent, String>>| {
            let block = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
                done.complete(match unsafe { content.as_ref() } {
                    Some(c) => Ok(SendContent(
                        unsafe { c.windows() }.to_vec(),
                        unsafe { c.displays() }.to_vec(),
                    )),
                    None => Err(error_text(err)),
                });
            });
            unsafe {
                SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                    true, false, &block,
                )
            };
            Ok(())
        },
    )?;
    match answer {
        Ok(content) => {
            *LAST_LIST.lock().unwrap() = Some((Instant::now(), content.clone()));
            Ok(content)
        }
        // Transient too: "The user declined TCCs" once in dogfood run 7, with the permission on.
        // Both the recorder and Remote Control use this, so the hint names neither.
        Err(e) => bail!(
            "cannot list windows ({e}); if this persists, check that Screen Recording is allowed for the app that started this process"
        ),
    }
}

/// The window list or screenshot request that still holds the permit, and for how long: a
/// request past its 5 s budget that never answered stalls screenshots (#2737).
pub fn outstanding_request() -> Option<(&'static str, Duration)> {
    GATE.outstanding()
}

/// Window list and screenshot requests so far, per operation (diagnostics).
pub fn request_stats() -> Vec<(&'static str, OpStats)> {
    GATE.stats()
}

/// The request that has held the permit for longer than [`STALLED_AFTER`] after its caller gave
/// up on it, and for how long. Nothing in this process can free that permit: a long-lived
/// process that sees one should exit and be started again, as RealTimeX's recorder recovers
/// from a stall (its `screensRecovered`), or its screenshots stay refused for good.
pub fn stalled_request() -> Option<(&'static str, Duration)> {
    GATE.stalled(STALLED_AFTER)
}

/// For the live stall check (#2737, and QA of the stall exit): with
/// `RTX_CAPTURE_TEST_STALL_SCREENSHOT=n`, the n-th screenshot request of the process never
/// answers, like a lost callback. In release builds too, so QA can check an installed build; it
/// only ever makes this process's own screenshots fail, and nothing sets it but a tester.
fn test_stall() -> bool {
    static SCREENSHOTS: AtomicU64 = AtomicU64::new(0);
    let n = SCREENSHOTS.fetch_add(1, Ordering::Relaxed) + 1;
    std::env::var("RTX_CAPTURE_TEST_STALL_SCREENSHOT")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        == Some(n)
}

/// Whether `e` is a request that is still pending (busy, timed out or stopped), not an answer.
pub fn is_pending(e: &anyhow::Error) -> bool {
    e.is::<Busy>() || e.is::<TimedOut>() || e.is::<Cancelled>()
}

/// Every window of these processes, at any layer and size, on screen or not, one line each: for
/// the session log when the meeting window disappears (what does the app show instead?).
pub fn window_dump(pids: &[i32]) -> Vec<String> {
    let Ok(windows) = shareable_windows() else {
        return vec![];
    };
    windows
        .iter()
        .filter_map(|w| {
            let app = unsafe { w.owningApplication() }?;
            let pid = unsafe { app.processID() };
            if !pids.contains(&pid) {
                return None;
            }
            let frame = unsafe { w.frame() };
            Some(format!(
                "{} pid {pid} {} layer {} {} {}x{} at {},{} {:?}",
                unsafe { w.windowID() },
                unsafe { app.bundleIdentifier() },
                unsafe { w.windowLayer() },
                if unsafe { w.isOnScreen() } {
                    "on-screen"
                } else {
                    "off-screen"
                },
                frame.size.width,
                frame.size.height,
                frame.origin.x,
                frame.origin.y,
                unsafe { w.title() }
                    .map(|t| t.to_string())
                    .unwrap_or_default(),
            ))
        })
        .collect()
}

/// The smallest window the picker offers: anything smaller is a helper or a badge, not a window
/// worth recording.
const PICKER_MIN: (f64, f64) = (200.0, 150.0);
/// The smallest window an agent may target (realtimex-ai-app#3055): only near-zero helpers are
/// left out; macOS Calculator in Basic mode is 198×350.
const AGENT_MIN: (f64, f64) = (40.0, 20.0);

/// App windows big enough to matter: normal ones (layer 0), and floating ones (above normal,
/// below the menu bar, e.g. Meet's picture-in-picture at layer 3), marked `floating`. The
/// picker's list: at least 200×150.
pub fn list_windows() -> Result<Vec<WindowInfo>> {
    list_windows_at_least(PICKER_MIN)
}

/// The same windows for an agent's window list (Remote Control's `windows` and accessibility):
/// small ones too, down to 40×20, but not apps' hidden helper windows (off screen and untitled,
/// such as each app's menu bar strip). A minimized window keeps its title.
pub fn list_agent_windows() -> Result<Vec<WindowInfo>> {
    let mut list = list_windows_at_least(AGENT_MIN)?;
    list.retain(|w| agent_window(w.on_screen, &w.title));
    Ok(list)
}

fn big_enough(width: f64, height: f64, (min_width, min_height): (f64, f64)) -> bool {
    width >= min_width && height >= min_height
}

/// Whether an agent is shown a window: on screen, or off it with a title (minimized).
fn agent_window(on_screen: bool, title: &str) -> bool {
    on_screen || !title.trim().is_empty()
}

fn list_windows_at_least(min: (f64, f64)) -> Result<Vec<WindowInfo>> {
    let mut out = vec![];
    for w in shareable_windows()? {
        let (layer, frame) = unsafe { (w.windowLayer(), w.frame()) };
        if !(0..=20).contains(&layer) || !big_enough(frame.size.width, frame.size.height, min) {
            continue;
        }
        let app = unsafe { w.owningApplication() };
        out.push(WindowInfo {
            id: unsafe { w.windowID() },
            pid: app.as_ref().map(|a| unsafe { a.processID() }).unwrap_or(-1),
            app: app
                .as_ref()
                .map(|a| unsafe { a.bundleIdentifier() }.to_string())
                .unwrap_or_default(),
            app_name: app
                .as_ref()
                .map(|a| unsafe { a.applicationName() }.to_string())
                .unwrap_or_default(),
            title: unsafe { w.title() }
                .map(|t| t.to_string())
                .unwrap_or_default(),
            on_screen: unsafe { w.isOnScreen() },
            frame: [
                frame.origin.x,
                frame.origin.y,
                frame.size.width,
                frame.size.height,
            ],
            floating: layer != 0,
            layer: None,
            unselectable_reason: None,
        });
    }
    Ok(out)
}

fn encode_jpeg(image: &CGImage) -> Result<Vec<u8>> {
    let data = CFMutableData::new(None, 0).context("CFMutableData")?;
    let dest = unsafe {
        CGImageDestination::with_data(&data, &CFString::from_static_str("public.jpeg"), 1, None)
    }
    .context("JPEG encoder")?;
    // NSDictionary/NSString/NSNumber are toll-free bridged to their CF counterparts.
    let key: &NSString = unsafe {
        &*(kCGImageDestinationLossyCompressionQuality as *const CFString as *const NSString)
    };
    let props = NSDictionary::from_retained_objects(&[key], &[NSNumber::new_f64(JPEG_QUALITY)]);
    let props_cf: &CFDictionary = unsafe { &*(Retained::as_ptr(&props) as *const CFDictionary) };
    unsafe {
        dest.add_image(image, Some(props_cf));
        if !dest.finalize() {
            bail!("JPEG encoding failed");
        }
    }
    Ok(data.to_vec())
}

/// Packed BGRA, as rtx-screens' shared image code reads it: 32-bit little-endian, alpha skipped.
const BGRA: u32 = CGImageAlphaInfo::NoneSkipFirst.0 | CGImageByteOrderInfo::Order32Little.0;
/// The same with alpha, the colours multiplied by it.
const BGRA_ALPHA: u32 =
    CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;

/// The thumbnail for change detection (THUMB_WIDTH × THUMB_HEIGHT grayscale): the picture's own
/// pixels, area-averaged by [`thumbnail_bgra`] as on every other platform. Drawn straight into a
/// 64×36 context, Core Graphics sampled the picture instead of averaging it, so the same screen
/// gave different cells at different sizes, and a wait that compared a screenshot's cells with
/// its smaller polls' always saw a change (QA of realtimex-ai-app#3055).
fn thumbnail(image: &CGImage) -> Result<Vec<u8>> {
    let (width, height) = (CGImage::width(Some(image)), CGImage::height(Some(image)));
    if width == 0 || height == 0 {
        bail!("the picture has no size");
    }
    let stride = width * 4;
    let mut pixels = vec![0u8; stride * height];
    let space = CGColorSpace::new_device_rgb().context("RGB color space")?;
    let ctx = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            stride,
            Some(&space),
            BGRA,
        )
    }
    .context("bitmap context")?;
    let rect = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(width as f64, height as f64),
    );
    CGContext::draw_image(Some(&ctx), rect, Some(image));
    drop(ctx);
    Ok(thumbnail_bgra(&Bgra {
        width,
        height,
        stride,
        data: &pixels,
    }))
}

/// Whether screenshots are read for text (Vision). The recorder needs it; Remote Control never
/// reads it, and it takes most of a screenshot's time, which a wait's polls can't spare.
static RECOGNIZE_TEXT: AtomicBool = AtomicBool::new(true);

/// Turn text recognition of screenshots off (or on) for this process.
pub fn set_text_recognition(on: bool) {
    RECOGNIZE_TEXT.store(on, Ordering::Relaxed);
}

/// Lines of text in the image, recognized on-device (Vision); empty if recognition fails.
fn recognize_text(image: &CGImage) -> Vec<TextLine> {
    let request = VNRecognizeTextRequest::new();
    request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
    request.setUsesLanguageCorrection(false);
    request.setAutomaticallyDetectsLanguage(true);
    let options = NSDictionary::<VNImageOption, AnyObject>::new();
    let handler = unsafe {
        VNImageRequestHandler::initWithCGImage_options(
            VNImageRequestHandler::alloc(),
            image,
            &options,
        )
    };
    let as_request: Retained<VNRequest> =
        Retained::into_super(Retained::into_super(request.clone()));
    if handler
        .performRequests_error(&NSArray::from_retained_slice(&[as_request]))
        .is_err()
    {
        return vec![];
    }
    let Some(results) = request.results() else {
        return vec![];
    };
    results
        .iter()
        .filter_map(|observation| {
            let best = observation.topCandidates(1).firstObject()?;
            // Vision boxes are normalized with the origin at the bottom left.
            let b = unsafe { observation.boundingBox() };
            Some(TextLine::new(
                &best.string().to_string(),
                best.confidence(),
                [
                    b.origin.x as f32,
                    (1.0 - b.origin.y - b.size.height) as f32,
                    b.size.width as f32,
                    b.size.height as f32,
                ],
            ))
        })
        .collect()
}

/// One screenshot through `filter`, at most `max_width` pixels wide, with its text: encoded only
/// if `options`' admission still holds once the picture is here (realtimex-ai-app#3638).
fn shoot(
    filter: &SCContentFilter,
    max_width: u32,
    what: &str,
    title: String,
    options: &CaptureOptions,
) -> Result<Shot> {
    let image = capture_image(filter, max_width, what, None)?;
    encode_admitted(options, image, |image| shot_of(&image, title))
}

/// The JPEG, thumbnail and text of a captured picture.
fn shot_of(image: &CGImage, title: String) -> Result<Shot> {
    Ok(Shot {
        jpeg: encode_jpeg(image)?,
        thumb: thumbnail(image)?,
        width: CGImage::width(Some(image)) as u32,
        height: CGImage::height(Some(image)) as u32,
        title,
        text: if RECOGNIZE_TEXT.load(Ordering::Relaxed) {
            recognize_text(image)
        } else {
            Vec::new()
        },
    })
}

/// The picture through `filter`, at most `max_width` pixels wide (scaled by ScreenCaptureKit).
/// A late picture is dropped: it never answers a later request.
fn capture_image(
    filter: &SCContentFilter,
    max_width: u32,
    what: &str,
    stop: Option<&AtomicBool>,
) -> Result<CFRetained<CGImage>> {
    let (width, height) = fit(filter, max_width, what)?;
    request_image(filter, &configuration(width, height), what, stop)
}

/// A picture of `width` × `height` pixels, without the pointer.
fn configuration(width: usize, height: usize) -> Retained<SCStreamConfiguration> {
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(width);
        config.setHeight(height);
        config.setShowsCursor(false);
    }
    config
}

fn request_image(
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
    what: &str,
    stop: Option<&AtomicBool>,
) -> Result<CFRetained<CGImage>> {
    let answer = GATE
        .run(
            "screenshot",
            stop,
            |done: Completion<Result<CFRetained<CGImage>, String>>| {
                if test_stall() {
                    // Never answered, like a lost callback: the permit stays held.
                    std::mem::forget(done);
                    return Ok(());
                }
                let block = RcBlock::new(move |image: *mut CGImage, err: *mut NSError| {
                    done.complete(match NonNull::new(image) {
                        Some(p) => Ok(unsafe { CFRetained::retain(p) }),
                        None => Err(error_text(err)),
                    });
                });
                unsafe {
                    SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
                        filter,
                        config,
                        Some(&block),
                    )
                };
                Ok(())
            },
        )
        .map_err(|e| match e.downcast::<TimedOut>() {
            Ok(_) => TimedOut {
                what: format!("screenshot of {what}"),
            }
            .into(),
            Err(e) => e,
        })?;
    answer.map_err(|e| anyhow!("screenshot of {what} failed: {e}"))
}

/// The size of `filter`'s picture scaled to at most `max_width` pixels wide.
fn fit(filter: &SCContentFilter, max_width: u32, what: &str) -> Result<(usize, usize)> {
    let (scale, rect) = unsafe { (filter.pointPixelScale() as f64, filter.contentRect()) };
    let (pw, ph) = (rect.size.width * scale, rect.size.height * scale);
    if pw < 1.0 || ph < 1.0 {
        bail!("{what} has no visible size");
    }
    let k = (max_width as f64 / pw).min(1.0);
    Ok(((pw * k).round() as usize, (ph * k).round() as usize))
}

/// Like [`fit`], with even sides for the 4:2:0 encoder.
pub(crate) fn fit_filter(filter: &SCContentFilter, max_width: u32) -> Result<(usize, usize)> {
    let (width, height) = fit(filter, max_width, "the display")?;
    Ok(((width & !1).max(2), (height & !1).max(2)))
}

/// The window [`capture_listed_window`] shot last, reused while the window list says it is the
/// same window: same id, owner and frame. A tick then asks ScreenCaptureKit once (the capture)
/// instead of listing every window of every app first (#2737).
struct Binding {
    id: u32,
    pid: i32,
    frame: [f64; 4],
    window: Retained<SCWindow>,
}

// An SCWindow is an immutable description (see SendContent).
unsafe impl Send for Binding {}

static BOUND: Mutex<Option<Binding>> = Mutex::new(None);
static BINDS_LISTED: AtomicU64 = AtomicU64::new(0);
static BINDS_REUSED: AtomicU64 = AtomicU64::new(0);

/// Windows bound by listing them, and captures that reused a binding (diagnostics).
pub fn binding_stats() -> (u64, u64) {
    (
        BINDS_LISTED.load(Ordering::Relaxed),
        BINDS_REUSED.load(Ordering::Relaxed),
    )
}

/// Screenshot window `id`, which the window list (`CGWindowListCopyWindowInfo`) says belongs to
/// process `pid` with `frame` (x, y, width, height in points) and `title`, at most `max_width`
/// pixels wide. `stop` ends the waits early.
///
/// ScreenCaptureKit's description of the window is listed once and reused while id, owner and
/// frame stay the same; a different owner is refused, never shot. A move or resize, or a
/// capture that answers with an error, lists it again; a timeout does not (the request is
/// still outstanding, and listing now would only queue behind it).
pub fn capture_listed_window(
    id: u32,
    pid: i32,
    frame: [f64; 4],
    title: &str,
    max_width: u32,
    stop: &AtomicBool,
) -> Result<Shot> {
    let none = CaptureOptions::default();
    capture_listed_window_with_options(id, pid, frame, title, max_width, stop, &none)
}

/// [`capture_listed_window`] for a caller that keeps windows out of its screenshots
/// (realtimex-ai-app#3638). The single-window filter shows that window and what is attached to
/// it, so the windows to exclude are not listed: the window asked for must not be one of them
/// ([`TargetExcluded`](crate::ExclusionError::TargetExcluded)), and the admission is asked once
/// the picture is here. An excluded window attached to it is not kept out
/// (realtimex-ai-app#4129). The binding is shared with [`capture_listed_window`]: it names the
/// window to shoot, nothing of the policy.
pub fn capture_listed_window_with_options(
    id: u32,
    pid: i32,
    frame: [f64; 4],
    title: &str,
    max_width: u32,
    stop: &AtomicBool,
    options: &CaptureOptions,
) -> Result<Shot> {
    exclusion::mac_policy(options.excluded(), Some(id), supported())?;
    let window = bound_window(id, pid, frame, stop)?;
    let filter = unsafe {
        SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
    };
    let image = capture_image(&filter, max_width, &format!("window {id}"), Some(stop))
        .inspect_err(|e| {
            if !is_pending(e) {
                unbind(id);
            }
        })?;
    encode_admitted(options, image, |image| shot_of(&image, title.to_string()))
}

/// Whether macOS offers to leave out, or add, the windows attached to a window (macOS 14.2).
pub fn attached_windows_supported() -> bool {
    supported()
        && AnyClass::get(c"SCStreamConfiguration")
            .is_some_and(|class| class.responds_to(sel!(setIncludeChildWindows:)))
}

/// A picture of one window at full scale, in memory only: nothing of it is encoded or read for
/// text before [`into_shot`](Self::into_shot) (realtimex-ai-app#4082).
pub struct WindowPicture {
    image: CFRetained<CGImage>,
    scale: f64,
}

impl WindowPicture {
    pub fn width(&self) -> usize {
        CGImage::width(Some(&self.image))
    }

    pub fn height(&self) -> usize {
        CGImage::height(Some(&self.image))
    }

    /// Pixels per point.
    pub fn scale(&self) -> f64 {
        self.scale
    }

    /// Top-down rows of `width * 4` bytes: blue, green, red, alpha, the colours multiplied by
    /// alpha. Where there is no window, all four are 0.
    pub fn bgra(&self) -> Result<Vec<u8>> {
        let (width, height) = (self.width(), self.height());
        let mut pixels = vec![0u8; width * 4 * height];
        draw(&self.image, width, height, BGRA_ALPHA, &mut pixels)?;
        Ok(pixels)
    }

    /// The picture without the empty space at its right and bottom, so scaled that the window
    /// itself, `window_width` points wide, is at most `max_width` pixels wide, and all of it at
    /// most `max_total`.
    pub fn into_shot(
        self,
        title: &str,
        window_width: f64,
        max_width: u32,
        max_total: u32,
    ) -> Result<Shot> {
        let (width, height) = (self.width(), self.height());
        let (used_width, used_height) = used(&self.bgra()?, width);
        if used_width == 0 {
            bail!("the picture is empty");
        }
        let used = (used_width.min(width), used_height.min(height));
        let window = window_width * self.scale;
        let (out_width, out_height) = scaled(used, window, max_width, max_total);
        let part = CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(used.0 as f64, used.1 as f64),
        );
        let image = CGImage::with_image_in_rect(Some(&self.image), part).context("cut")?;
        if (out_width, out_height) == used {
            return shot_of(&image, title.to_string());
        }
        let mut pixels = vec![0u8; out_width * 4 * out_height];
        let ctx = draw(&image, out_width, out_height, BGRA_ALPHA, &mut pixels)?;
        let image = CGBitmapContextCreateImage(Some(&ctx)).context("scale")?;
        shot_of(&image, title.to_string())
    }
}

/// Columns and rows of `bgra` (rows of `width` pixels) up to the last one with anything in it.
fn used(bgra: &[u8], width: usize) -> (usize, usize) {
    let (mut columns, mut rows) = (0, 0);
    for (y, row) in bgra.chunks_exact(width * 4).enumerate() {
        if let Some(x) = row.as_chunks::<4>().0.iter().rposition(|p| p[3] != 0) {
            columns = columns.max(x + 1);
            rows = y + 1;
        }
    }
    (columns, rows)
}

/// The size of a picture of `used` pixels in which the window is `window` pixels wide.
fn scaled(used: (usize, usize), window: f64, max_width: u32, max_total: u32) -> (usize, usize) {
    let k = (f64::from(max_width) / window.max(1.0))
        .min(f64::from(max_total) / used.0 as f64)
        .min(1.0);
    let side = |n: usize| ((n as f64 * k).round() as usize).max(1);
    (side(used.0), side(used.1))
}

/// Draws all of `image` into `pixels`, `width` × `height` of them.
fn draw(
    image: &CGImage,
    width: usize,
    height: usize,
    format: u32,
    pixels: &mut [u8],
) -> Result<CFRetained<CGContext>> {
    assert!(pixels.len() >= width * 4 * height);
    let space = CGColorSpace::new_device_rgb().context("RGB color space")?;
    let data = pixels.as_mut_ptr().cast();
    let ctx =
        unsafe { CGBitmapContextCreate(data, width, height, 8, width * 4, Some(&space), format) }
            .context("bitmap context")?;
    CGContext::set_interpolation_quality(Some(&ctx), CGInterpolationQuality::High);
    let all = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(width as f64, height as f64),
    );
    CGContext::draw_image(Some(&ctx), all, Some(image));
    Ok(ctx)
}

/// A picture at full scale of a window the list describes (as for [`capture_listed_window`]),
/// `canvas` points large, with the windows attached to it or without them. From macOS 14.2 (see
/// [`attached_windows_supported`]).
///
/// What is shown starts at the canvas's top left: the window, or with windows that stick out of
/// it, the rectangle around all of them. A canvas too small for that gets a smaller picture.
/// It keeps no window out: not for a caller with windows to exclude (realtimex-ai-app#4129).
pub fn capture_listed_window_picture(
    id: u32,
    pid: i32,
    frame: [f64; 4],
    canvas: (f64, f64),
    attached: bool,
    stop: &AtomicBool,
) -> Result<WindowPicture> {
    if !attached_windows_supported() {
        bail!("pictures with or without attached windows need macOS 14.2 or later");
    }
    let window = bound_window(id, pid, frame, stop)?;
    let filter = unsafe {
        SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
    };
    let what = format!("window {id}");
    let scale = f64::from(unsafe { filter.pointPixelScale() });
    let (width, height) = (canvas.0 * scale, canvas.1 * scale);
    if width < 1.0 || height < 1.0 {
        bail!("{what} has no visible size");
    }
    let config = configuration(width.round() as usize, height.round() as usize);
    unsafe { config.setIncludeChildWindows(attached) };
    let image = request_image(&filter, &config, &what, Some(stop)).inspect_err(|e| {
        if !is_pending(e) {
            unbind(id);
        }
    })?;
    Ok(WindowPicture { image, scale })
}

fn bound_window(
    id: u32,
    pid: i32,
    frame: [f64; 4],
    stop: &AtomicBool,
) -> Result<Retained<SCWindow>> {
    if let Some(b) = BOUND.lock().unwrap().as_ref() {
        if b.id == id && b.pid == pid && same_frame(&b.frame, &frame) {
            BINDS_REUSED.fetch_add(1, Ordering::Relaxed);
            return Ok(b.window.clone());
        }
    }
    BINDS_LISTED.fetch_add(1, Ordering::Relaxed);
    let window = shareable_content_until(Some(stop))?
        .0
        .into_iter()
        .find(|w| unsafe { w.windowID() } == id)
        .ok_or_else(|| anyhow!("window {id} is gone"))?;
    // Some windows are listed without an owning application; one that names another process is
    // not the window the list described.
    if let Some(owner) = unsafe { window.owningApplication() }.map(|a| unsafe { a.processID() }) {
        if owner != pid {
            bail!("window {id} belongs to process {owner} now, not {pid}");
        }
    }
    *BOUND.lock().unwrap() = Some(Binding {
        id,
        pid,
        frame,
        window: window.clone(),
    });
    Ok(window)
}

fn unbind(id: u32) {
    let mut bound = BOUND.lock().unwrap();
    if bound.as_ref().is_some_and(|b| b.id == id) {
        *bound = None;
    }
}

/// Frames within half a point: the same position, size and display.
fn same_frame(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.5)
}

/// Screenshot one window at most `max_width` pixels wide.
pub fn capture_window(id: u32, max_width: u32) -> Result<Shot> {
    capture_window_with_options(id, max_width, &CaptureOptions::default())
}

/// [`capture_window`] for a caller that keeps windows out of its screenshots
/// (realtimex-ai-app#3638): the single-window filter shows that window and what is attached to
/// it, so the window asked for must only not be one of them, and nothing is listed to find them.
/// An excluded window attached to it is not kept out (realtimex-ai-app#4129).
pub fn capture_window_with_options(
    id: u32,
    max_width: u32,
    options: &CaptureOptions,
) -> Result<Shot> {
    exclusion::mac_policy(options.excluded(), Some(id), supported())?;
    let window = recent_content()?
        .0
        .into_iter()
        .find(|w| unsafe { w.windowID() } == id)
        .ok_or_else(|| anyhow!("window {id} is gone"))?;
    let title = unsafe { window.title() }
        .map(|t| t.to_string())
        .unwrap_or_default();
    let filter = unsafe {
        SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
    };
    shoot(&filter, max_width, &format!("window {id}"), title, options)
}

/// Screenshot the main display (what a presenting user most often shares), at most `max_width`
/// pixels wide.
pub fn capture_display(max_width: u32) -> Result<Shot> {
    capture_display_on(None, max_width)
}

/// Screenshot `display` (an id from [`displays`]; None: the main display), at most `max_width`
/// pixels wide. A display that isn't attached is [`DisplayNotFound`], never another one.
pub fn capture_display_on(display: Option<&str>, max_width: u32) -> Result<Shot> {
    capture_display_on_with_options(display, max_width, &CaptureOptions::default())
}

/// [`capture_display_on`] without `options`' windows (realtimex-ai-app#3638). With none, it is
/// the same capture (and reuses a recent window list the same way). With some, each is resolved
/// in a fresh window list, owned by its process, and left out by the display filter itself; if
/// any can't be, nothing is captured: never a filter without it, or another capture path.
pub fn capture_display_on_with_options(
    display: Option<&str>,
    max_width: u32,
    options: &CaptureOptions,
) -> Result<Shot> {
    let number = display_number(display)?;
    let filter = if options.excluded().is_empty() {
        display_filter(number)?.0
    } else {
        excluding_display_filter(number, options)?
    };
    shoot(&filter, max_width, "the display", "display".into(), options)
}

/// How screenshots here keep windows out: the display filter's excluded windows, from macOS 14
/// (SCScreenshotManager); none before.
pub fn exclusion_support() -> ExclusionSupport {
    if supported() {
        ExclusionSupport {
            mechanism: "screencapturekit-exclude",
            display: true,
            window: true,
        }
    } else {
        exclusion::NO_SUPPORT
    }
}

/// Whether every window in `options` could be kept out now: each listed in a fresh window list
/// (all windows, on screen or not) and owned by its process. Captures nothing.
pub fn validate_exclusions(options: &CaptureOptions) -> Result<()> {
    let windows = exclusion::mac_policy(options.excluded(), None, supported())?;
    if !windows.is_empty() {
        resolve_windows(&windows, &shareable_content()?.0)?;
    }
    Ok(())
}

/// The filter of `display` (picked as [`display_filter`] does) with `options`' windows left out.
/// Always from a fresh list: a window must be the one named now, not 2 s ago.
fn excluding_display_filter(
    display: Option<u32>,
    options: &CaptureOptions,
) -> Result<Retained<SCContentFilter>> {
    let windows = exclusion::mac_policy(options.excluded(), None, supported())?;
    let content = shareable_content()?;
    let excluded = resolve_windows(&windows, &content.0)?;
    let found = pick_display(&content.1, display)?;
    Ok(unsafe {
        SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            found,
            &NSArray::from_retained_slice(&excluded),
        )
    })
}

/// `windows` (id, pid) in `listed`, each owned by its process.
fn resolve_windows(
    windows: &[(u32, i32)],
    listed: &[Retained<SCWindow>],
) -> Result<Vec<Retained<SCWindow>>> {
    Ok(exclusion::resolve_mac(windows, |id| {
        let window = listed.iter().find(|w| unsafe { w.windowID() } == id)?;
        let owner = unsafe { window.owningApplication() }.map(|a| unsafe { a.processID() });
        Some((window.clone(), owner))
    })?)
}

/// A display id as CoreGraphics numbers it; anything else names no display here.
pub(crate) fn display_number(display: Option<&str>) -> Result<Option<u32>> {
    match display {
        None => Ok(None),
        Some(id) => match id.parse::<u32>() {
            Ok(number) => Ok(Some(number)),
            Err(_) => Err(DisplayNotFound(id.to_string()).into()),
        },
    }
}

/// The filter of `display` and its id: the one named, or for None the main display, else the
/// first one. A named display missing from a recent list is looked for in a fresh one before it
/// counts as gone (it may have just been attached). It excludes no window: for the live view
/// and screenshots without exclusions only (see [`excluding_display_filter`]).
pub(crate) fn display_filter(display: Option<u32>) -> Result<(Retained<SCContentFilter>, u32)> {
    let displays = match display {
        Some(id) if !has_display(&recent_content()?.1, id) => shareable_content()?.1,
        _ => recent_content()?.1,
    };
    let found = pick_display(&displays, display)?;
    let filter = unsafe {
        SCContentFilter::initWithDisplay_excludingWindows(
            SCContentFilter::alloc(),
            found,
            &NSArray::new(),
        )
    };
    Ok((filter, unsafe { found.displayID() }))
}

/// `display` in `displays`, or for None the main display, else the first one.
fn pick_display(
    displays: &[Retained<SCDisplay>],
    display: Option<u32>,
) -> Result<&Retained<SCDisplay>> {
    match display {
        Some(id) => displays
            .iter()
            .find(|d| unsafe { d.displayID() } == id)
            .ok_or_else(|| anyhow::Error::from(DisplayNotFound(id.to_string()))),
        None => {
            let main = CGMainDisplayID();
            displays
                .iter()
                .find(|d| unsafe { d.displayID() } == main)
                .or(displays.first())
                .ok_or_else(|| anyhow!("no display to screenshot"))
        }
    }
}

fn has_display(displays: &[Retained<SCDisplay>], id: u32) -> bool {
    displays.iter().any(|d| unsafe { d.displayID() } == id)
}

/// The same picture as [`capture_display`], as a live-view video frame: from one continuous
/// stream, not a screenshot per frame (#2683).
pub fn capture_display_frame(max_width: u32) -> Result<crate::Frame> {
    capture_display_frame_on(None, max_width)
}

/// The same picture as [`capture_display_on`], as a live-view video frame.
pub fn capture_display_frame_on(display: Option<&str>, max_width: u32) -> Result<crate::Frame> {
    crate::macos_stream::display_frame(display_number(display)?, max_width)
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayMirrorsDisplay(display: u32) -> u32;
    fn CGDisplayCopyDisplayMode(display: u32) -> *const std::ffi::c_void;
    fn CGDisplayModeGetPixelWidth(mode: *const std::ffi::c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *const std::ffi::c_void) -> usize;
    fn CGDisplayModeRelease(mode: *const std::ffi::c_void);
}

/// The displays that show something of their own (a mirror's copy is left out), in the picker's
/// order. CoreGraphics only, so no ScreenCaptureKit request (and its one-at-a-time gate) is
/// taken: it works at the lock screen and the login window too (realtimex-link#12).
pub fn displays() -> Result<Vec<DisplayInfo>> {
    displays_named(&screen_names())
}

/// The displays with names read before: CoreGraphics only, so another thread than the main one
/// may ask (AppKit's names may not be read there).
pub fn displays_named(names: &std::collections::HashMap<u32, String>) -> Result<Vec<DisplayInfo>> {
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    // SAFETY: the buffer holds `ids.len()` ids and CoreGraphics writes at most that many.
    let error = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if error != 0 {
        bail!("cannot list the displays (CoreGraphics error {error})");
    }
    let main = CGMainDisplayID();
    let mut list: Vec<DisplayInfo> = ids[..count.min(ids.len() as u32) as usize]
        .iter()
        .copied()
        // A display in a mirror set other than its main one shows the same picture.
        .filter(|&id| unsafe { CGDisplayMirrorsDisplay(id) } == 0)
        .map(|id| {
            // SAFETY: plain getters; the mode is released here.
            let bounds = unsafe { CGDisplayBounds(id) };
            let (mut width, mut height) = (bounds.size.width, bounds.size.height);
            unsafe {
                let mode = CGDisplayCopyDisplayMode(id);
                if !mode.is_null() {
                    let (w, h) = (CGDisplayModeGetPixelWidth(mode), CGDisplayModeGetPixelHeight(mode));
                    if w > 0 && h > 0 {
                        (width, height) = (w as f64, h as f64);
                    }
                    CGDisplayModeRelease(mode);
                }
            }
            DisplayInfo {
                id: id.to_string(),
                name: names.get(&id).cloned().unwrap_or_default(),
                primary: id == main,
                x: bounds.origin.x.round() as i32,
                y: bounds.origin.y.round() as i32,
                width: width as u32,
                height: height as u32,
                scale: if bounds.size.width > 0.0 {
                    width / bounds.size.width
                } else {
                    1.0
                },
            }
        })
        .collect();
    crate::sort_displays(&mut list);
    Ok(list)
}

/// AppKit's names of the displays (`NSScreen.localizedName`) by display id; empty where AppKit
/// has no screens (no window server connection yet, the login window).
fn screen_names() -> std::collections::HashMap<u32, String> {
    use objc2::runtime::Bool;
    use objc2::sel;
    let mut names = std::collections::HashMap::new();
    let Some(class) = AnyClass::get(c"NSScreen") else {
        return names;
    };
    let key = NSString::from_str("NSScreenNumber");
    // SAFETY: NSScreen's documented class and instance methods, on objects AppKit returns.
    unsafe {
        let screens: *mut NSArray<AnyObject> = msg_send![class, screens];
        let Some(screens) = screens.as_ref() else {
            return names;
        };
        for screen in screens.iter() {
            let description: *mut AnyObject = msg_send![&*screen, deviceDescription];
            if description.is_null() {
                continue;
            }
            let number: *mut AnyObject = msg_send![description, objectForKey: &*key];
            if number.is_null() {
                continue;
            }
            let id: u32 = msg_send![number, unsignedIntValue];
            let named: Bool = msg_send![&*screen, respondsToSelector: sel!(localizedName)];
            if !named.as_bool() {
                continue;
            }
            let name: *mut NSString = msg_send![&*screen, localizedName];
            if let Some(name) = name.as_ref() {
                names.insert(id, name.to_string());
            }
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture's thumbnail is its pixels' (image::thumbnail_bgra), whichever way it came: the
    /// same picture always gives the same cells, so a wait sees no change where there is none.
    #[test]
    fn a_pictures_thumbnail_is_its_pixels_area_averaged() {
        let (width, height) = (1280usize, 1024usize);
        let stride = width * 4;
        // Text-like detail: thin dark lines and dots on white, which sampling would alias.
        let mut pixels = vec![255u8; stride * height];
        for y in 0..height {
            for x in 0..width {
                if y % 7 == 0 || (x * 13 + y * 7) % 23 == 0 {
                    let at = y * stride + x * 4;
                    pixels[at..at + 3].copy_from_slice(&[(x % 256) as u8, 40, (y % 256) as u8]);
                }
            }
        }
        let expected = thumbnail_bgra(&Bgra { width, height, stride, data: &pixels });
        let space = CGColorSpace::new_device_rgb().unwrap();
        let ctx = unsafe {
            CGBitmapContextCreate(pixels.as_mut_ptr().cast(), width, height, 8, stride, Some(&space), BGRA)
        }
        .unwrap();
        let image = CGBitmapContextCreateImage(Some(&ctx)).unwrap();
        drop(ctx);
        let thumb = thumbnail(&image).unwrap();
        assert_eq!(thumb.len(), crate::image::THUMB_WIDTH * crate::image::THUMB_HEIGHT);
        assert_eq!(thumb, expected);
    }

    /// A window of `w` × `h` at the top left of a clear canvas.
    fn picture(canvas: (usize, usize), w: usize, h: usize, scale: f64) -> WindowPicture {
        let mut pixels = vec![0u8; canvas.0 * 4 * canvas.1];
        for y in 0..h {
            pixels[y * canvas.0 * 4..][..w * 4].fill(255);
        }
        let space = CGColorSpace::new_device_rgb().unwrap();
        let data = pixels.as_mut_ptr().cast();
        let (width, height) = canvas;
        let ctx = unsafe {
            CGBitmapContextCreate(data, width, height, 8, width * 4, Some(&space), BGRA_ALPHA)
        }
        .unwrap();
        let image = CGBitmapContextCreateImage(Some(&ctx)).unwrap();
        WindowPicture { image, scale }
    }

    #[test]
    fn a_pictures_pixels_are_top_down_and_clear_where_nothing_is() {
        let p = picture((6, 4), 3, 2, 1.0);
        let pixels = p.bgra().unwrap();
        let alpha: Vec<u8> = pixels.as_chunks::<4>().0.iter().map(|p| p[3]).collect();
        let (on, off) = ([255, 255, 255, 0, 0, 0], [0; 6]);
        assert_eq!(alpha, [on, on, off, off].concat());
        assert_eq!(used(&pixels, 6), (3, 2));
        assert_eq!(used(&[0; 6 * 4 * 4], 6), (0, 0));
    }

    /// realtimex-ai-app#4082: a menu that sticks out makes the picture larger, not the window
    /// smaller.
    #[test]
    fn the_window_keeps_its_size_whatever_sticks_out_of_it() {
        // 1280 points at 2x is 2560 pixels, shown 1920 wide.
        assert_eq!(scaled((2560, 1600), 2560.0, 1920, 3840), (1920, 1200));
        assert_eq!(scaled((2960, 1600), 2560.0, 1920, 3840), (2220, 1200));
        // Small windows are not enlarged, and a very wide picture gives in.
        assert_eq!(scaled((900, 500), 640.0, 1920, 3840), (900, 500));
        assert_eq!(scaled((6000, 1000), 1000.0, 1920, 3000), (3000, 500));

        set_text_recognition(false);
        let size = |p: WindowPicture, points, max| {
            let shot = p.into_shot("made up", points, max, 3840).unwrap();
            (shot.width, shot.height)
        };
        assert_eq!(size(picture((900, 700), 640, 400, 2.0), 320.0, 1920), (640, 400));
        assert_eq!(size(picture((900, 700), 800, 400, 2.0), 320.0, 320), (400, 200));
        assert!(picture((90, 70), 0, 0, 1.0).into_shot("", 9.0, 9, 9).is_err());
        set_text_recognition(true);
    }

    #[test]
    fn agents_see_small_windows_the_picker_leaves_out() {
        // macOS Calculator, Basic: 198×350.
        assert!(!big_enough(198.0, 350.0, PICKER_MIN));
        assert!(big_enough(198.0, 350.0, AGENT_MIN));
        assert!(!big_enough(30.0, 350.0, AGENT_MIN));
        assert!(!big_enough(198.0, 10.0, AGENT_MIN));
        // Hidden, untitled helpers (an app's 1280×24 menu bar strip) stay out; minimized ones in.
        assert!(!agent_window(false, ""));
        assert!(agent_window(false, "fixture.txt"));
        assert!(agent_window(true, ""));
    }

    /// The checks that need no window list come before any ScreenCaptureKit request
    /// (realtimex-ai-app#3638): these windows don't exist, so a listing or a capture would have
    /// failed otherwise. Needs no Screen Recording permission.
    #[test]
    fn exclusion_checks_run_before_anything_is_listed_or_captured() {
        use crate::{ExcludedWindow, ExclusionError};
        let id = u32::MAX - 7;
        let options = CaptureOptions::excluding([ExcludedWindow::MacWindow {
            window_id: id,
            pid: i32::MAX,
        }]);
        let refused = |result: Result<Shot>| result.err().and_then(|e| e.downcast().ok());
        let expected = if supported() {
            ExclusionError::TargetExcluded
        } else {
            ExclusionError::Unavailable {
                reason: exclusion::MACOS_TOO_OLD,
            }
        };
        assert_eq!(
            refused(capture_window_with_options(id, 640, &options)),
            Some(expected.clone())
        );
        let stop = AtomicBool::new(false);
        let frame = [0.0, 0.0, 640.0, 480.0];
        assert_eq!(
            refused(capture_listed_window_with_options(
                id, 1, frame, "", 640, &stop, &options
            )),
            Some(expected)
        );

        let windows_identity = ExcludedWindow::Hwnd { hwnd: 1, pid: 1 };
        let options = CaptureOptions::excluding([windows_identity.clone()]);
        let stale = if supported() {
            ExclusionError::Stale {
                window: windows_identity,
                reason: exclusion::WRONG_PLATFORM_IDENTITY,
            }
        } else {
            ExclusionError::Unavailable {
                reason: exclusion::MACOS_TOO_OLD,
            }
        };
        assert_eq!(
            refused(capture_display_on_with_options(None, 640, &options)),
            Some(stale.clone())
        );
        assert_eq!(
            validate_exclusions(&options)
                .err()
                .and_then(|e| e.downcast().ok()),
            Some(stale)
        );
        // Nothing to keep out: nothing to check, and nothing listed.
        assert!(validate_exclusions(&CaptureOptions::default()).is_ok());
    }

    #[test]
    fn exclusion_is_supported_where_screenshots_are() {
        let support = exclusion_support();
        assert_eq!(support.display, supported());
        assert_eq!(support.window, supported());
        assert_eq!(
            support.mechanism,
            if supported() {
                "screencapturekit-exclude"
            } else {
                "none"
            }
        );
    }
}
