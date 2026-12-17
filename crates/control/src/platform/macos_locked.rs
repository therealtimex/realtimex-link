//! The lock screen's picture (realtimex-link#11, Addendum 8 / S2b): while the owner's session is
//! locked, ScreenCaptureKit gives a blank picture; a display stream
//! (rtx_screens::macos_locked_stream) shows the lock screen, and CGDisplayCreateImage where that
//! stream doesn't work. Only then are they used; ScreenCaptureKit stays the normal path.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use rtx_screens::image::{encode_jpeg_bgra, thumbnail_bgra, Bgra};

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayCreateImage(display: u32) -> *const c_void;
    fn CGImageGetWidth(image: *const c_void) -> usize;
    fn CGImageGetHeight(image: *const c_void) -> usize;
    fn CGImageGetBytesPerRow(image: *const c_void) -> usize;
    fn CGImageGetBitsPerPixel(image: *const c_void) -> usize;
    fn CGImageGetDataProvider(image: *const c_void) -> *const c_void;
    fn CGDataProviderCopyData(provider: *const c_void) -> *const c_void;
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(object: *const c_void);
    fn CFDataGetLength(data: *const c_void) -> isize;
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFDictionaryGetValue(dictionary: *const c_void, key: *const c_void) -> *const c_void;
    fn CFStringCreateWithCString(allocator: *const c_void, text: *const i8, encoding: u32) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, kind: isize, value: *mut c_void) -> bool;
}

/// Whether this session's screen is locked (`CGSSessionScreenIsLocked`, present only then).
pub fn screen_locked() -> bool {
    // SAFETY: CF calls on a dictionary and key this function owns and releases.
    unsafe {
        let dictionary = CGSessionCopyCurrentDictionary();
        if dictionary.is_null() {
            return false;
        }
        let key = CFStringCreateWithCString(std::ptr::null(), c"CGSSessionScreenIsLocked".as_ptr(), 0x0800_0100);
        let value = CFDictionaryGetValue(dictionary, key);
        let mut locked: i32 = 0;
        // kCFNumberSInt32Type; a CFBoolean reads the same way.
        let read = !value.is_null() && CFNumberGetValue(value, 3, (&mut locked as *mut i32).cast());
        CFRelease(key);
        CFRelease(dictionary);
        read && locked != 0
    }
}

/// The CoreGraphics id of `display` (None: the main display); one that isn't attached is
/// `DisplayNotFound` (realtimex-link#12).
fn display_id(display: Option<&str>) -> Result<u32> {
    let Some(id) = display else {
        // SAFETY: a plain getter.
        return Ok(unsafe { CGMainDisplayID() });
    };
    // CoreGraphics only: this runs on the capture worker, where AppKit (the names) isn't used.
    let mut ids = [0u32; 32];
    let mut count = 0u32;
    // SAFETY: the buffer holds `ids.len()` ids and CoreGraphics writes at most that many.
    let listed = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) } == 0;
    let attached = &ids[..count.min(ids.len() as u32) as usize];
    match id.parse::<u32>() {
        Ok(number) if listed && attached.contains(&number) => Ok(number),
        _ => Err(rtx_screens::DisplayNotFound(id.to_string()).into()),
    }
}

/// The picture of `display` (None: the main display) as packed BGRA rows, through
/// CGDisplayCreateImage.
fn display_bgra<T>(id: u32, with: impl FnOnce(&Bgra) -> Result<T>) -> Result<T> {
    // SAFETY: CG and CF objects made and released here; the bytes are read while the data lives.
    unsafe {
        let image = CGDisplayCreateImage(id);
        if image.is_null() {
            // Another display than the main one: unavailable in this state, so its viewer falls
            // back to the main display (realtimex-link#12, design risk 2).
            if id != CGMainDisplayID() {
                return Err(rtx_screens::DisplayUnavailable(id.to_string()).into());
            }
            bail!("the display can't be captured");
        }
        let (width, height, stride) = (CGImageGetWidth(image), CGImageGetHeight(image), CGImageGetBytesPerRow(image));
        if CGImageGetBitsPerPixel(image) != 32 {
            CFRelease(image);
            bail!("the display's picture isn't 32-bit");
        }
        let data = CGDataProviderCopyData(CGImageGetDataProvider(image));
        if data.is_null() {
            CFRelease(image);
            bail!("the display's picture has no data");
        }
        let bytes = std::slice::from_raw_parts(CFDataGetBytePtr(data), CFDataGetLength(data) as usize);
        let result = if bytes.len() < stride * height {
            Err(anyhow::anyhow!("the display's picture is short"))
        } else {
            with(&Bgra { width, height, stride, data: bytes })
        };
        CFRelease(data);
        CFRelease(image);
        result
    }
}

fn shot(image: &Bgra, max_width: u32) -> Result<super::super::Shot> {
    let (jpeg, width, height) = encode_jpeg_bgra(image, max_width as usize)?;
    Ok(super::super::Shot {
        jpeg,
        thumb: thumbnail_bgra(image),
        width: width as u32,
        height: height as u32,
        title: "display".into(),
        text: Vec::new(),
    })
}

/// A screenshot of the lock screen.
pub fn screenshot(display: Option<&str>, max_width: u32) -> Result<super::super::Shot> {
    let id = display_id(display)?;
    match rtx_screens::macos_locked_stream::frame(id) {
        Ok(frame) => shot(&Bgra {
            width: frame.width as usize,
            height: frame.height as usize,
            stride: frame.width as usize * 4,
            data: &frame.data,
        }, max_width),
        Err(_) => display_bgra(id, |image| shot(image, max_width)),
    }
}

/// A live-view frame of the lock screen.
pub fn frame(display: Option<&str>, max_width: u32) -> Result<super::super::Frame> {
    let id = display_id(display)?;
    match rtx_screens::macos_locked_stream::frame(id) {
        Ok(frame) => {
            let mut streamed = streamed();
            streamed.retain(|s| s.display.as_deref() != display);
            streamed.push(Streamed { display: display.map(str::to_string), id, checked: Instant::now() });
            super::frame_came_from(super::super::FrameFrom::LockStream);
            Ok(frame.fitted(max_width))
        }
        Err(_) => {
            super::frame_came_from(super::super::FrameFrom::LockImage);
            display_bgra(id, |image| Ok(super::super::Frame::scaled(image, max_width)))
        }
    }
}

/// A display whose lock screen a stream shows, and when it was last checked that the session is
/// locked and the display attached.
struct Streamed {
    display: Option<String>,
    id: u32,
    checked: Instant,
}

static STREAMED: Mutex<Vec<Streamed>> = Mutex::new(Vec::new());
/// A check is running.
static CHECKING: AtomicBool = AtomicBool::new(false);

/// A check this old is made again, meanwhile the stream goes on.
const CHECK_AGAIN: Duration = Duration::from_secs(1);
/// A check older than this says nothing: the picture waits for a new one.
const CHECK_LASTS: Duration = Duration::from_secs(10);

fn streamed() -> std::sync::MutexGuard<'static, Vec<Streamed>> {
    STREAMED.lock().unwrap_or_else(|p| p.into_inner())
}

/// The next picture of a lock screen already streamed, without asking WindowServer anything
/// (realtimex-link#18): whether the session is locked and which displays there are took 0.2 to
/// 1.2 s each, before every picture. They are asked on a thread of their own instead; a session
/// that was unlocked meanwhile shows through the same stream until the answer comes. None: ask
/// the usual way.
pub fn streamed_frame(display: Option<&str>, max_width: u32) -> Option<super::super::Frame> {
    let (id, age) = streamed()
        .iter()
        .find(|s| s.display.as_deref() == display)
        .map(|s| (s.id, s.checked.elapsed()))?;
    if age >= CHECK_LASTS {
        return None;
    }
    if age >= CHECK_AGAIN && !CHECKING.swap(true, Ordering::SeqCst) {
        let display = display.map(str::to_string);
        std::thread::spawn(move || {
            check_again(display);
            CHECKING.store(false, Ordering::SeqCst);
        });
    }
    match rtx_screens::macos_locked_stream::frame(id) {
        Ok(frame) => {
            super::frame_came_from(super::super::FrameFrom::LockStream);
            Some(frame.fitted(max_width))
        }
        Err(_) => {
            streamed().retain(|s| s.id != id);
            None
        }
    }
}

fn check_again(display: Option<String>) {
    let asked = Instant::now();
    let locked = screen_locked();
    let id = display_id(display.as_deref()).ok();
    let mut streamed = streamed();
    if !locked {
        streamed.clear();
        return;
    }
    streamed.retain(|s| s.display != display || Some(s.id) == id);
    if let Some(found) = streamed.iter_mut().find(|s| s.display == display) {
        found.checked = asked;
    }
}
