//! Input for the login-window job (realtimex-link#11, Addendum 5): what a request the daemon
//! marked `via:job` becomes. The same key table, held-key rules and mapping as CGEventPost
//! (I2, I5) give the key code; this adds the character codes and the modifier sequence
//! (Addendum 4) and sends the datagrams on the channel the job made (`--input-fd`). With no
//! channel, a `via:job` request fails: nothing falls back to CGEventPost under Secure Input
//! (C4). Nothing typed is logged (I7).

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::OnceLock;

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::jobinput::{self, Event};

static CHANNEL: OnceLock<OwnedFd> = OnceLock::new();

/// Take the job's channel (fd 3 from the bridge). It never goes to this process's children
/// (C1): close-on-exec.
pub fn set_channel(fd: i32) {
    // SAFETY: the fd the bridge handed this process, owned from here on.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: fcntl and setsockopt on that fd. A 2 s send timeout bounds a slow job (I1).
    unsafe {
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        let timeout = libc::timeval { tv_sec: 2, tv_usec: 0 };
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&timeout as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    let _ = CHANNEL.set(fd);
}

fn unavailable(message: &str) -> anyhow::Error {
    super::super::InputError { code: "input-unavailable", message: message.to_string() }.into()
}

/// How long the job may take to answer. It posts in milliseconds; its first post asks TCC and
/// WindowServer, which take longer at a busy lock screen.
const ANSWER_LIMIT: Duration = Duration::from_secs(5);

/// Send the events, in order, and wait for the job to say macOS took them (realtimex-link#18):
/// a request is only performed when they were posted.
pub fn send(events: &[Event]) -> anyhow::Result<()> {
    // Never 0 (no answer asked), and not an earlier helper's numbers: its late answers may still
    // be on the channel, which outlives each helper.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let Some(last) = events.len().checked_sub(1) else {
        return Ok(());
    };
    let sequence = (std::process::id() << 12).wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed)).max(1);
    let channel = CHANNEL
        .get()
        .ok_or_else(|| unavailable("Input at the login window isn't available in this session"))?;
    for (index, event) in events.iter().enumerate() {
        let bytes = if index == last { jobinput::asking(*event, sequence) } else { event.encode() };
        // SAFETY: one datagram on the SOCK_DGRAM socketpair this process owns.
        let sent = unsafe { libc::send(channel.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), 0) };
        if sent != bytes.len() as isize {
            return Err(unavailable("The login window's input didn't answer"));
        }
    }
    match answer(channel, sequence) {
        Some(0) => Ok(()),
        // The code only (an IOReturn): nothing typed.
        Some(status) => Err(unavailable(&format!("macOS didn't take the input (0x{:08x})", status as u32))),
        None => Err(unavailable("The login window's input didn't answer")),
    }
}

/// The job's answer to `sequence`, skipping older ones; None when none came in time.
fn answer(channel: &OwnedFd, sequence: u32) -> Option<i32> {
    let deadline = Instant::now() + ANSWER_LIMIT;
    let mut buffer = [0u8; jobinput::SIZE];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        let mut ready = libc::pollfd { fd: channel.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one pollfd, and a read into a buffer whose length is passed; never waits past
        // the poll.
        let read = unsafe {
            if libc::poll(&mut ready, 1, left.as_millis().max(1) as libc::c_int) < 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                return None;
            }
            libc::recv(channel.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), libc::MSG_DONTWAIT)
        };
        if read < 0 {
            match std::io::Error::last_os_error().kind() {
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted => continue,
                _ => return None,
            }
        }
        if read == 0 {
            return None;
        }
        if let Some((answered, status)) = jobinput::read_reply(&buffer[..read as usize]) {
            if answered == sequence {
                return Some(status);
            }
        }
    }
}

/// A text at most this long is typed through the job: passwords, not documents (the job also
/// has a rate limit).
const MAX_TEXT: usize = 256;

/// `text` as the keys that type it (realtimex-link#18): a paste doesn't reach a password field
/// at the login window or the lock screen, so it is typed there. Checked whole first: nothing is
/// typed when a character has no key. A line break at the end (copied with the text) is dropped,
/// never pressed as Return.
pub fn text_keys(text: &str) -> anyhow::Result<Vec<(u16, char, bool)>> {
    let text = text.trim_end_matches(['\r', '\n']);
    let refused = |message: &str| super::super::InputError { code: "text-not-typeable", message: message.to_string() };
    if text.chars().count() > MAX_TEXT {
        return Err(refused("That text is too long to type at the login window or the lock screen").into());
    }
    text.chars()
        .map(|c| {
            (!c.is_control())
                .then(|| super::char_key(c))
                .flatten()
                .map(|(code, shift)| (code, c, shift))
                .ok_or_else(|| {
                    refused(
                        "Nothing was typed: that text has a character this Mac's login window or lock screen \
                         can't be sent from here. Type it with the keyboard instead.",
                    )
                    .into()
                })
        })
        .collect()
}

/// NX Shift bit, the same value as kCGEventFlagMaskShift.
pub const SHIFT: u32 = 0x0002_0000;
/// The left Shift key (kVK_Shift).
pub const SHIFT_KEY: u16 = 0x38;

/// The character code that goes with a key that types none of its own (Addendum 4): Return,
/// keypad Enter, Tab, Delete (Backspace) and Escape. Others (arrows, function keys) need only
/// their key code.
pub fn special_char_code(code: u16) -> u16 {
    match code {
        0x24 => 0x0d,
        0x4c => 0x03,
        0x30 => 0x09,
        0x33 => 0x7f,
        0x35 => 0x1b,
        _ => 0,
    }
}

/// A key's events for the job: a character's code from its own value when it is printable,
/// else from the special table. A character that needs Shift and isn't part of a shortcut gets
/// Shift around it as a modifier change (`held` is the mask without it), as the
/// TextEdit check showed CGEvent-style flags alone lose it.
pub fn key_events(code: u16, character: Option<char>, needs_shift: bool, held: u32, down: bool) -> Vec<Event> {
    let char_code = character
        .filter(|c| (*c as u32) < 0x1_0000 && !c.is_control())
        .map_or_else(|| special_char_code(code), |c| c as u16);
    let shifted = needs_shift && held & SHIFT == 0;
    let flags = if shifted { held | SHIFT } else { held };
    let key = Event::Key { code, char_code, orig_char_code: char_code, down, flags };
    match (shifted, down) {
        (false, _) => vec![key],
        (true, true) => vec![Event::Flags { code: SHIFT_KEY, mask: flags }, key],
        (true, false) => vec![key, Event::Flags { code: SHIFT_KEY, mask: held }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pasted_password_is_typed_whole_or_not_at_all() {
        let keys = text_keys("aB1!\n").expect("US characters");
        let typed: String = keys.iter().map(|&(_, c, _)| c).collect();
        assert_eq!(typed, "aB1!", "no Return for the copied line break");
        assert_eq!(keys.iter().map(|&(_, _, shift)| shift).collect::<Vec<_>>(), [false, true, false, true]);
        for text in ["ab\u{1ec7}", "a\nb", "a\tb"] {
            let error = text_keys(text).unwrap_err();
            let code = error.downcast_ref::<super::super::super::InputError>().map(|e| e.code);
            assert_eq!(code, Some("text-not-typeable"), "{text:?}");
        }
        assert!(text_keys(&"a".repeat(MAX_TEXT + 1)).is_err());
    }

    #[test]
    fn the_answer_to_this_request_is_the_one_that_counts() {
        use std::os::fd::IntoRawFd;
        let (ours, theirs) = std::os::unix::net::UnixDatagram::pair().unwrap();
        // SAFETY: the socket's own fd, owned from here on.
        let ours = unsafe { OwnedFd::from_raw_fd(ours.into_raw_fd()) };
        theirs.send(&jobinput::reply(4, 0)).unwrap();
        theirs.send(&jobinput::reply(5, -536870207)).unwrap();
        assert_eq!(answer(&ours, 5), Some(-536870207));
        drop(theirs);
        assert_eq!(answer(&ours, 6), None);
    }

    #[test]
    fn keys_that_type_nothing_still_carry_their_codes() {
        for code in [0x24u16, 0x30, 0x33] {
            assert_ne!(special_char_code(code), 0, "{code:#x}");
        }
        match key_events(0x24, None, false, 0, true)[..] {
            [Event::Key { char_code: 0x0d, orig_char_code: 0x0d, .. }] => {}
            ref other => panic!("{other:?}"),
        }
        match key_events(0x00, Some('a'), false, 0, true)[..] {
            [Event::Key { code: 0x00, char_code: 97, .. }] => {}
            ref other => panic!("{other:?}"),
        }
    }

    /// The TextEdit check (Addendum 4): each shifted character is Shift down as a flags change,
    /// the key with Shift in its mask, then Shift up; unshifted ones carry no Shift.
    #[test]
    fn shift_goes_around_each_character_that_needs_it() {
        let text = "Ab1!xZ?_+{}|:\"<>~ @#$%^&*()";
        for c in text.chars() {
            let (code, shift) = super::super::char_key(c).expect("every character has a US key");
            let down = key_events(code, Some(c), shift, 0, true);
            let up = key_events(code, Some(c), shift, 0, false);
            if shift {
                assert_eq!(down[0], Event::Flags { code: SHIFT_KEY, mask: SHIFT }, "{c}");
                assert!(matches!(down[1], Event::Key { down: true, flags: SHIFT, .. }), "{c}");
                assert!(matches!(up[0], Event::Key { down: false, flags: SHIFT, .. }), "{c}");
                assert_eq!(up[1], Event::Flags { code: SHIFT_KEY, mask: 0 }, "{c}");
            } else {
                assert!(matches!(down[..], [Event::Key { flags: 0, .. }]), "{c}");
            }
        }
        // Shift already held (a shortcut): no extra change.
        assert_eq!(key_events(0x00, Some('A'), true, SHIFT, true).len(), 1);
    }

    /// I5: the job's key codes are the CGEvent path's (one table).
    #[test]
    fn both_paths_use_the_same_key_codes() {
        for c in ['a', 'Z', '1', '!', ' ', '/'] {
            let (code, _) = super::super::char_key(c).unwrap();
            match key_events(code, Some(c), false, 0, true).last() {
                Some(Event::Key { code: sent, .. }) => assert_eq!(*sent, code, "{c}"),
                other => panic!("{other:?}"),
            }
        }
    }
}
