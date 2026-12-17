//! The lock screen's picture as one continuous stream (realtimex-link#18). ScreenCaptureKit is
//! blank while a session is locked, and a CGDisplayCreateImage per picture waits for a
//! WindowServer busy with the lock screen: 2 to 8 seconds each on an Intel Mac mini, so typing
//! looked stuck. `CGDisplayStream` also shows the lock screen (S2b), and macOS pushes a picture
//! when the screen changes. Full size: whoever asks scales it.
//!
//! The calls are looked up when needed, not linked: Apple has deprecated them, and a macOS
//! without them must still start Link (the caller falls back to CGDisplayCreateImage).

use std::ffi::{c_char, c_void, CStr};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};

use crate::Frame;

/// 'BGRA'.
const PIXEL_FORMAT_BGRA: i32 = 0x4247_5241;
/// At most this many pictures a second: the lock screen's wallpaper may move all the time.
const MAX_FPS: f64 = 10.0;
/// How long the first picture may take (about 1 s measured on a busy Mac mini).
const FIRST_FRAME: Duration = Duration::from_secs(3);
/// A stream nobody has asked a picture of for this long stops.
const IDLE_STOP: Duration = Duration::from_secs(5);
/// CGDisplayStreamFrameStatus.
const FRAME_COMPLETE: i32 = 0;
const STOPPED: i32 = 3;
const IOSURFACE_READ_ONLY: u32 = 1;

type CreateFn = unsafe extern "C" fn(
    display: u32,
    width: usize,
    height: usize,
    format: i32,
    properties: *const c_void,
    queue: *const c_void,
    handler: *const c_void,
) -> *const c_void;
type StreamFn = unsafe extern "C" fn(stream: *const c_void) -> i32;

extern "C" {
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFTypeDictionaryKeyCallBacks: [u8; 0];
    static kCFTypeDictionaryValueCallBacks: [u8; 0];
    fn CFRelease(object: *const c_void);
    fn CFNumberCreate(allocator: *const c_void, kind: isize, value: *const c_void) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> *const c_void;
}

#[link(name = "IOSurface", kind = "framework")]
extern "C" {
    fn IOSurfaceLock(surface: *const c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceUnlock(surface: *const c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceGetBaseAddress(surface: *const c_void) -> *const u8;
    fn IOSurfaceGetBytesPerRow(surface: *const c_void) -> usize;
    fn IOSurfaceGetWidth(surface: *const c_void) -> usize;
    fn IOSurfaceGetHeight(surface: *const c_void) -> usize;
}

/// `name` in the frameworks this process has loaded, or null.
fn symbol(name: &CStr) -> *mut c_void {
    // SAFETY: a lookup by a C string; -2 is macOS's RTLD_DEFAULT.
    unsafe { dlsym(-2isize as *mut c_void, name.as_ptr()) }
}

struct Calls {
    create: CreateFn,
    start: StreamFn,
    stop: StreamFn,
}

fn calls() -> Option<Calls> {
    let create = symbol(c"CGDisplayStreamCreateWithDispatchQueue");
    let start = symbol(c"CGDisplayStreamStart");
    let stop = symbol(c"CGDisplayStreamStop");
    if create.is_null() || start.is_null() || stop.is_null() {
        return None;
    }
    // SAFETY: these are the functions' C signatures (CGDisplayStream.h).
    unsafe {
        Some(Calls {
            create: std::mem::transmute::<*mut c_void, CreateFn>(create),
            start: std::mem::transmute::<*mut c_void, StreamFn>(start),
            stop: std::mem::transmute::<*mut c_void, StreamFn>(stop),
        })
    }
}

#[derive(Default)]
struct State {
    frame: Option<Frame>,
    stopped: bool,
}

#[derive(Default)]
struct Latest {
    state: Mutex<State>,
    arrived: Condvar,
}

struct Running {
    display: u32,
    stream: *const c_void,
    stop: StreamFn,
    latest: Arc<Latest>,
    _queue: DispatchRetained<DispatchQueue>,
    started: Instant,
    last_asked: Instant,
}

// SAFETY: a CGDisplayStream may be used from any thread; this one only behind RUNNING's lock.
unsafe impl Send for Running {}

impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: the stream this made, stopped and released once; macOS holds its own
        // references to the handler and the queue for a picture still on its way.
        unsafe {
            (self.stop)(self.stream);
            CFRelease(self.stream);
        }
    }
}

static RUNNING: Mutex<Vec<Running>> = Mutex::new(Vec::new());

/// The newest full-size picture of `display` from its stream, started on first use. An error
/// when this macOS has no such stream or it gives no picture: ask CGDisplayCreateImage then.
pub fn frame(display: u32) -> Result<Frame> {
    let (latest, started) = stream(display)?;
    // Only a stream that just started is waited for: one that stays silent must not cost every
    // request this long.
    let patience = FIRST_FRAME.saturating_sub(started.elapsed());
    let state = latest.state.lock().unwrap();
    let (state, _) = latest
        .arrived
        .wait_timeout_while(state, patience, |s| s.frame.is_none() && !s.stopped)
        .unwrap();
    if state.stopped {
        bail!("the lock screen's stream stopped");
    }
    state.frame.clone().ok_or_else(|| anyhow!("the lock screen's stream sent no picture"))
}

fn stream(display: u32) -> Result<(Arc<Latest>, Instant)> {
    let mut running = RUNNING.lock().unwrap();
    running.retain(|r| r.display != display || !r.latest.state.lock().unwrap().stopped);
    if let Some(r) = running.iter_mut().find(|r| r.display == display) {
        r.last_asked = Instant::now();
        return Ok((r.latest.clone(), r.started));
    }
    let made = start(display)?;
    let found = (made.latest.clone(), made.started);
    if running.is_empty() {
        std::thread::spawn(stop_when_idle);
    }
    running.push(made);
    Ok(found)
}

fn start(display: u32) -> Result<Running> {
    let calls = calls().ok_or_else(|| anyhow!("this macOS has no display stream"))?;
    let info = crate::macos::displays_named(&Default::default())?
        .into_iter()
        .find(|d| d.id == display.to_string())
        .ok_or_else(|| anyhow!("the display isn't listed"))?;
    let latest = Arc::new(Latest::default());
    let sink = latest.clone();
    let handler = RcBlock::new(
        move |status: i32, _time: u64, surface: *const c_void, _update: *const c_void| {
            let frame = if status == FRAME_COMPLETE && !surface.is_null() {
                // SAFETY: macOS keeps the surface alive during this call.
                unsafe { copied(surface) }
            } else {
                None
            };
            if frame.is_none() && status != STOPPED {
                return;
            }
            let mut state = sink.state.lock().unwrap();
            state.stopped |= status == STOPPED;
            if frame.is_some() {
                state.frame = frame;
            }
            sink.arrived.notify_all();
        },
    );
    let queue = DispatchQueue::new("com.realtimex.rtx-capture.lock-screen", None);
    let properties = properties();
    // SAFETY: the stream copies the handler and keeps the queue and properties it needs; the
    // properties made here are released here.
    let stream = unsafe {
        let stream = (calls.create)(
            display,
            info.width as usize,
            info.height as usize,
            PIXEL_FORMAT_BGRA,
            properties,
            (&*queue as *const DispatchQueue).cast(),
            RcBlock::as_ptr(&handler).cast(),
        );
        if !properties.is_null() {
            CFRelease(properties);
        }
        stream
    };
    if stream.is_null() {
        bail!("the lock screen's stream wasn't made");
    }
    let now = Instant::now();
    let made = Running {
        display,
        stream,
        stop: calls.stop,
        latest,
        _queue: queue,
        started: now,
        last_asked: now,
    };
    // SAFETY: the stream made above.
    let error = unsafe { (calls.start)(stream) };
    if error != 0 {
        bail!("the lock screen's stream didn't start (CoreGraphics error {error})");
    }
    Ok(made)
}

/// The stream's frame rate limit as its properties dictionary (null: none, no limit).
fn properties() -> *const c_void {
    let key = symbol(c"kCGDisplayStreamMinimumFrameTime").cast::<*const c_void>();
    if key.is_null() {
        return std::ptr::null();
    }
    let interval = 1.0 / MAX_FPS;
    // SAFETY: the key is a CFString constant; the number is kept by the dictionary, so this
    // reference to it is released.
    unsafe {
        // kCFNumberDoubleType
        let number = CFNumberCreate(std::ptr::null(), 13, (&interval as *const f64).cast());
        let dictionary = CFDictionaryCreate(
            std::ptr::null(),
            key,
            &number,
            1,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast(),
        );
        CFRelease(number);
        dictionary
    }
}

/// The picture in `surface` as packed BGRA rows.
unsafe fn copied(surface: *const c_void) -> Option<Frame> {
    if IOSurfaceLock(surface, IOSURFACE_READ_ONLY, std::ptr::null_mut()) != 0 {
        return None;
    }
    let (width, height) = (IOSurfaceGetWidth(surface), IOSurfaceGetHeight(surface));
    let stride = IOSurfaceGetBytesPerRow(surface);
    let base = IOSurfaceGetBaseAddress(surface);
    let frame = (!base.is_null() && width > 0 && height > 0 && stride >= width * 4).then(|| {
        let mut data = Vec::with_capacity(width * height * 4);
        for row in 0..height {
            data.extend_from_slice(std::slice::from_raw_parts(base.add(row * stride), width * 4));
        }
        Frame {
            data: data.into(),
            width: width as u32,
            height: height as u32,
            seq: crate::next_frame_seq(),
        }
    });
    IOSurfaceUnlock(surface, IOSURFACE_READ_ONLY, std::ptr::null_mut());
    frame
}

/// Stops each stream nobody has asked a picture of in IDLE_STOP; ends with the last one.
fn stop_when_idle() {
    loop {
        std::thread::sleep(IDLE_STOP / 2);
        let mut running = RUNNING.lock().unwrap();
        running.retain(|r| r.last_asked.elapsed() < IDLE_STOP);
        if running.is_empty() {
            return;
        }
    }
}
