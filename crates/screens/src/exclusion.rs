//! Windows that must never appear in a screenshot, such as RealTimeX's own call bar over the
//! meeting it records (realtimex-ai-app#3638).
//!
//! The caller names them by native identity in each call's [`CaptureOptions`]. A capture given
//! any either keeps every one out inside the platform's capture filter or fails with an
//! [`ExclusionError`]: never an empty filter, another capture path or a picture with one in it.
//! Nothing here is process-global, so captures that pass none (Remote Control's, and the
//! functions without options) work exactly as before.
//!
//! The checks are platform-independent, so they are tested everywhere; the platform modules
//! (`macos`, `win`, `x11`) supply the window lists and the capture calls.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// A window to keep out of screenshots, by the identity its platform gives it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ExcludedWindow {
    /// macOS: the window number (CGWindowID) and the process that owns the window.
    MacWindow { window_id: u32, pid: i32 },
    /// Windows: the HWND as an unsigned 64-bit value, never truncated, and its owning process.
    Hwnd { hwnd: u64, pid: u32 },
}

type Admission = Arc<dyn Fn() -> bool + Send + Sync>;

/// What one capture call must respect. The default (no windows, no admission) is the capture as
/// it always was.
#[derive(Clone, Default)]
pub struct CaptureOptions {
    /// Immutable once made: a new policy is a new value, never a change seen by a capture
    /// already under way.
    exclude: Arc<[ExcludedWindow]>,
    // Other platforms capture nothing to admit.
    #[cfg_attr(
        not(any(target_os = "macos", windows, target_os = "linux")),
        allow(dead_code)
    )]
    admit: Option<Admission>,
}

impl CaptureOptions {
    /// Keep `windows` out of the picture. Each must still be the window named (listed, and owned
    /// by its process) when the capture runs, or the capture fails instead.
    pub fn excluding(windows: impl IntoIterator<Item = ExcludedWindow>) -> Self {
        Self {
            exclude: windows.into_iter().collect(),
            admit: None,
        }
    }

    /// Asked after the picture arrives and before any JPEG, thumbnail or text recognition. false:
    /// the picture is dropped unencoded and the call fails with [`ExclusionError::Withdrawn`].
    /// The recorder answers from its policy revision, so a policy change while a request was out
    /// discards that request's picture.
    pub fn with_admission(self, admit: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            admit: Some(Arc::new(admit)),
            ..self
        }
    }

    /// The windows to keep out; empty for a capture as it always was.
    pub fn excluded(&self) -> &[ExcludedWindow] {
        &self.exclude
    }

    /// The caller's admission, asked once; true when there is none.
    #[cfg_attr(
        not(any(target_os = "macos", windows, target_os = "linux")),
        allow(dead_code)
    )]
    fn admits(&self) -> bool {
        self.admit.as_ref().is_none_or(|admit| admit())
    }
}

/// Why a capture with [`CaptureOptions`] took no picture, or dropped the one it took. Downcast
/// it from the `anyhow::Error`. Its text is short and bounded: numbers and fixed reasons, never a
/// window title or a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExclusionError {
    /// This platform, OS version or backend can't keep windows out of the picture.
    Unavailable { reason: &'static str },
    /// A window to exclude is not (or no longer) the window named, or can't be checked.
    Stale {
        window: ExcludedWindow,
        reason: &'static str,
    },
    /// The window asked for is one to exclude.
    TargetExcluded,
    /// The admission said no after the picture arrived; it was dropped unencoded.
    Withdrawn,
}

impl fmt::Display for ExclusionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable { reason } => {
                write!(f, "screenshot exclusion is unavailable ({reason})")
            }
            Self::Stale {
                window: ExcludedWindow::MacWindow { window_id, pid },
                reason,
            } => write!(
                f,
                "excluded window {window_id} of process {pid} is stale ({reason})"
            ),
            Self::Stale {
                window: ExcludedWindow::Hwnd { hwnd, pid },
                reason,
            } => write!(
                f,
                "excluded HWND {hwnd} of process {pid} is stale ({reason})"
            ),
            Self::TargetExcluded => write!(f, "the window asked for is excluded from screenshots"),
            Self::Withdrawn => write!(f, "the screenshot was withdrawn before encoding"),
        }
    }
}

impl std::error::Error for ExclusionError {}

/// How this platform keeps windows out of screenshots, and for which captures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExclusionSupport {
    /// "screencapturekit-exclude" (macOS 14+), "wda-excludefromcapture" (Windows 10 2004+) or
    /// "none".
    pub mechanism: &'static str,
    /// Display captures can keep windows out.
    pub display: bool,
    /// Window captures can be given windows to keep out.
    pub window: bool,
}

/// No exclusion at all: a nonempty set fails.
pub(crate) const NO_SUPPORT: ExclusionSupport = ExclusionSupport {
    mechanism: "none",
    display: false,
    window: false,
};

// Unavailable reasons.
pub(crate) const UNSUPPORTED_PLATFORM: &str = "unsupported-platform";
pub(crate) const MACOS_TOO_OLD: &str = "macos-too-old";
pub(crate) const WINDOWS_BUILD_TOO_OLD: &str = "windows-build-too-old";
/// The build number could not be read: never taken as new enough.
pub(crate) const WINDOWS_BUILD_UNKNOWN: &str = "windows-build-unknown";
// Stale reasons.
pub(crate) const NOT_LISTED: &str = "not-listed";
pub(crate) const OWNER_MISMATCH: &str = "owner-mismatch";
pub(crate) const OWNER_UNKNOWN: &str = "owner-unknown";
pub(crate) const GONE: &str = "gone";
pub(crate) const AFFINITY_NOT_SET: &str = "affinity-not-set";
pub(crate) const WRONG_PLATFORM_IDENTITY: &str = "wrong-platform-identity";

/// SetWindowDisplayAffinity's WDA_EXCLUDEFROMCAPTURE: the window shows on the monitor only.
pub(crate) const WDA_EXCLUDEFROMCAPTURE: u32 = 0x11;
/// Windows 10 2004, the first build with WDA_EXCLUDEFROMCAPTURE; before it, WDA_MONITOR leaves
/// a black rectangle over the scene instead.
pub(crate) const MIN_WINDOWS_BUILD: u32 = 19041;

/// `encode(picture)`, if the caller's admission still holds now that the picture has arrived;
/// else the picture is dropped unencoded and the call fails with [`ExclusionError::Withdrawn`].
/// Every capture goes through this between its picture and its JPEG, thumbnail and text, so an
/// admission is asked exactly once, and only about a picture that exists.
#[cfg_attr(
    not(any(target_os = "macos", windows, target_os = "linux")),
    allow(dead_code)
)]
pub(crate) fn encode_admitted<P, T>(
    options: &CaptureOptions,
    picture: P,
    encode: impl FnOnce(P) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if !options.admits() {
        drop(picture);
        return Err(ExclusionError::Withdrawn.into());
    }
    encode(picture)
}

/// The macOS checks that need no window list, in order: the OS (`supported`: ScreenCaptureKit
/// screenshots, macOS 14), every identity a `MacWindow`, and for a window capture its `target`
/// not one of them. The windows to keep out as (window id, pid); none for an empty set, which
/// adds no requirement at all.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn mac_policy(
    set: &[ExcludedWindow],
    target: Option<u32>,
    supported: bool,
) -> Result<Vec<(u32, i32)>, ExclusionError> {
    if set.is_empty() {
        return Ok(Vec::new());
    }
    if !supported {
        return Err(ExclusionError::Unavailable {
            reason: MACOS_TOO_OLD,
        });
    }
    let windows = set
        .iter()
        .map(|window| match *window {
            ExcludedWindow::MacWindow { window_id, pid } => Ok((window_id, pid)),
            ExcludedWindow::Hwnd { .. } => Err(ExclusionError::Stale {
                window: window.clone(),
                reason: WRONG_PLATFORM_IDENTITY,
            }),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if target.is_some_and(|id| windows.iter().any(|&(window_id, _)| window_id == id)) {
        return Err(ExclusionError::TargetExcluded);
    }
    Ok(windows)
}

/// Each of `windows` as `find` lists it (the window, and its owning process if it has one), in
/// order. One that isn't listed, has no owner or has another owner fails the whole set: a filter
/// without it would let it into the picture.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn resolve_mac<W>(
    windows: &[(u32, i32)],
    mut find: impl FnMut(u32) -> Option<(W, Option<i32>)>,
) -> Result<Vec<W>, ExclusionError> {
    windows
        .iter()
        .map(|&(window_id, pid)| {
            let stale = |reason| ExclusionError::Stale {
                window: ExcludedWindow::MacWindow { window_id, pid },
                reason,
            };
            match find(window_id) {
                None => Err(stale(NOT_LISTED)),
                Some((_, None)) => Err(stale(OWNER_UNKNOWN)),
                Some((_, Some(owner))) if owner != pid => Err(stale(OWNER_MISMATCH)),
                Some((window, Some(_))) => Ok(window),
            }
        })
        .collect()
}

/// What Windows says about one live HWND.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct HwndState {
    /// GetWindowThreadProcessId's process.
    pub pid: u32,
    /// GetWindowDisplayAffinity's value; None if it could not be read.
    pub affinity: Option<u32>,
}

/// The Windows checks, in order: the OS `build` (19041+), every identity an `Hwnd`, for a window
/// capture its `target` (a u32 id, as `capture_window` takes it) not one of them, then each
/// window as `state` finds it (None: not a window): alive, owned by its process, and with
/// WDA_EXCLUDEFROMCAPTURE set. An empty set adds no requirement and looks nothing up.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn check_hwnds(
    set: &[ExcludedWindow],
    target: Option<u32>,
    build: Option<u32>,
    mut state: impl FnMut(u64) -> Option<HwndState>,
) -> Result<(), ExclusionError> {
    if set.is_empty() {
        return Ok(());
    }
    match build {
        None => {
            return Err(ExclusionError::Unavailable {
                reason: WINDOWS_BUILD_UNKNOWN,
            })
        }
        Some(build) if build < MIN_WINDOWS_BUILD => {
            return Err(ExclusionError::Unavailable {
                reason: WINDOWS_BUILD_TOO_OLD,
            })
        }
        Some(_) => {}
    }
    let windows = set
        .iter()
        .map(|window| match *window {
            ExcludedWindow::Hwnd { hwnd, pid } => Ok((hwnd, pid)),
            ExcludedWindow::MacWindow { .. } => Err(ExclusionError::Stale {
                window: window.clone(),
                reason: WRONG_PLATFORM_IDENTITY,
            }),
        })
        .collect::<Result<Vec<_>, _>>()?;
    // A target id carries the HWND's low 32 bits (`capture_window`'s convention), which is all
    // of a window handle Windows uses: matching on them refuses every spelling of the target.
    if target.is_some_and(|id| windows.iter().any(|&(hwnd, _)| hwnd as u32 == id)) {
        return Err(ExclusionError::TargetExcluded);
    }
    for &(hwnd, pid) in &windows {
        let stale = |reason| ExclusionError::Stale {
            window: ExcludedWindow::Hwnd { hwnd, pid },
            reason,
        };
        let Some(found) = state(hwnd) else {
            return Err(stale(GONE));
        };
        if found.pid != pid {
            return Err(stale(OWNER_MISMATCH));
        }
        if found.affinity != Some(WDA_EXCLUDEFROMCAPTURE) {
            return Err(stale(AFFINITY_NOT_SET));
        }
    }
    Ok(())
}

/// Where no window can be kept out: fine for an empty set, else unsupported-platform.
#[cfg_attr(any(target_os = "macos", windows), allow(dead_code))]
pub(crate) fn unsupported(options: &CaptureOptions) -> Result<(), ExclusionError> {
    if options.excluded().is_empty() {
        Ok(())
    } else {
        Err(ExclusionError::Unavailable {
            reason: UNSUPPORTED_PLATFORM,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn mac(window_id: u32, pid: i32) -> ExcludedWindow {
        ExcludedWindow::MacWindow { window_id, pid }
    }

    fn hwnd(hwnd: u64, pid: u32) -> ExcludedWindow {
        ExcludedWindow::Hwnd { hwnd, pid }
    }

    fn stale(window: ExcludedWindow, reason: &'static str) -> ExclusionError {
        ExclusionError::Stale { window, reason }
    }

    #[test]
    fn identities_round_trip_through_json_with_the_hwnd_whole() {
        let window = mac(31088, 52043);
        let json = serde_json::to_string(&window).unwrap();
        assert_eq!(json, r#"{"kind":"macWindow","windowId":31088,"pid":52043}"#);
        assert_eq!(
            serde_json::from_str::<ExcludedWindow>(&json).unwrap(),
            window
        );

        // Above 2^53 a JavaScript number would round it; here it stays exact.
        for value in [(1u64 << 53) + 1, u64::MAX, 0xFFFF_FFFF_8000_1234] {
            let window = hwnd(value, 4242);
            let json = serde_json::to_string(&window).unwrap();
            assert_eq!(
                json,
                format!(r#"{{"kind":"hwnd","hwnd":{value},"pid":4242}}"#)
            );
            assert_eq!(
                serde_json::from_str::<ExcludedWindow>(&json).unwrap(),
                window
            );
        }
        assert_eq!(
            serde_json::from_str::<ExcludedWindow>(
                r#"{"kind":"hwnd","hwnd":9007199254740993,"pid":1}"#
            )
            .unwrap(),
            hwnd(9_007_199_254_740_993, 1)
        );

        for bad in [
            r#"{"kind":"window","windowId":1,"pid":2}"#,
            r#"{"kind":"macWindow","windowId":1}"#,
            r#"{"kind":"macWindow","windowId":-1,"pid":2}"#,
            r#"{"kind":"hwnd","hwnd":18446744073709551616,"pid":2}"#,
            r#"{"kind":"hwnd","hwnd":1.5,"pid":2}"#,
            r#"{"windowId":1,"pid":2}"#,
        ] {
            assert!(
                serde_json::from_str::<ExcludedWindow>(bad).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn options_keep_the_windows_given_and_default_to_none() {
        assert!(CaptureOptions::default().excluded().is_empty());
        assert!(CaptureOptions::excluding([]).excluded().is_empty());
        let options = CaptureOptions::excluding([mac(1, 2), hwnd(3, 4)]).with_admission(|| true);
        assert_eq!(options.excluded(), &[mac(1, 2), hwnd(3, 4)]);
        assert_eq!(options.clone().excluded(), options.excluded());
    }

    #[test]
    fn empty_options_add_no_requirement_anywhere() {
        // No windows: no platform check or lookup, whatever the OS, so the capture takes the
        // path it always took. An admission alone does not change that.
        let empty = CaptureOptions::default().with_admission(|| true);
        assert!(empty.excluded().is_empty());
        assert_eq!(mac_policy(empty.excluded(), Some(7), false), Ok(vec![]));
        assert_eq!(
            check_hwnds(empty.excluded(), Some(7), None, |_| panic!(
                "looked a window up"
            )),
            Ok(())
        );
        assert_eq!(unsupported(&empty), Ok(()));
        assert_eq!(
            unsupported(&CaptureOptions::excluding([mac(1, 2)])),
            Err(ExclusionError::Unavailable {
                reason: UNSUPPORTED_PLATFORM
            })
        );
    }

    #[test]
    fn the_admission_is_asked_once_after_the_picture_and_before_encoding() {
        struct Picture(Arc<Mutex<Vec<&'static str>>>);
        impl Drop for Picture {
            fn drop(&mut self) {
                self.0.lock().unwrap().push("picture dropped");
            }
        }
        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let asked = Arc::new(AtomicUsize::new(0));
        let shoot = |answer: bool| {
            log.lock().unwrap().clear();
            let (log_, asked_) = (log.clone(), asked.clone());
            let options = CaptureOptions::excluding([mac(1, 2)]).with_admission(move || {
                asked_.fetch_add(1, Ordering::SeqCst);
                log_.lock().unwrap().push("admission");
                answer
            });
            log.lock().unwrap().push("picture");
            let picture = Picture(log.clone());
            let result = encode_admitted(&options, picture, |picture| {
                log.lock().unwrap().push("encode");
                drop(picture);
                Ok(42)
            });
            let order = log.lock().unwrap().clone();
            (result, order)
        };

        let (result, order) = shoot(true);
        assert_eq!(result.unwrap(), 42);
        assert_eq!(order, ["picture", "admission", "encode", "picture dropped"]);
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        let (result, order) = shoot(false);
        assert_eq!(
            result.unwrap_err().downcast_ref(),
            Some(&ExclusionError::Withdrawn)
        );
        // Dropped before the call returned, never encoded.
        assert_eq!(order, ["picture", "admission", "picture dropped"]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);

        // No admission: straight to encoding.
        let encoded = encode_admitted(&CaptureOptions::default(), 5, |n| Ok(n * 2));
        assert_eq!(encoded.unwrap(), 10);
    }

    #[test]
    fn mac_policy_checks_the_os_then_identities_then_the_target() {
        let set = [mac(10, 100), mac(11, 100)];
        assert_eq!(mac_policy(&set, None, true), Ok(vec![(10, 100), (11, 100)]));
        assert_eq!(
            mac_policy(&set, Some(12), true),
            Ok(vec![(10, 100), (11, 100)])
        );
        assert_eq!(
            mac_policy(&set, Some(11), true),
            Err(ExclusionError::TargetExcluded)
        );
        assert_eq!(
            mac_policy(&set, Some(11), false),
            Err(ExclusionError::Unavailable {
                reason: MACOS_TOO_OLD
            })
        );
        let windows_identity = hwnd(10, 100);
        assert_eq!(
            mac_policy(&[mac(10, 100), windows_identity.clone()], Some(10), true),
            Err(stale(windows_identity, WRONG_PLATFORM_IDENTITY))
        );
    }

    #[test]
    fn mac_windows_resolve_only_when_listed_and_owned_by_their_process() {
        // id -> (the window, its owner)
        let listed = |id: u32| match id {
            10 => Some(("ten", Some(100))),
            11 => Some(("eleven", Some(200))),
            12 => Some(("twelve", None)),
            _ => None,
        };
        assert_eq!(resolve_mac(&[(10, 100)], listed), Ok(vec!["ten"]));
        assert_eq!(
            resolve_mac(&[(10, 100), (11, 200)], listed),
            Ok(vec!["ten", "eleven"])
        );
        assert_eq!(
            resolve_mac(&[(10, 100), (13, 100)], listed),
            Err(stale(mac(13, 100), NOT_LISTED))
        );
        assert_eq!(
            resolve_mac(&[(11, 100)], listed),
            Err(stale(mac(11, 100), OWNER_MISMATCH))
        );
        assert_eq!(
            resolve_mac(&[(12, 100)], listed),
            Err(stale(mac(12, 100), OWNER_UNKNOWN))
        );
        assert_eq!(resolve_mac::<&str>(&[], listed), Ok(vec![]));
    }

    #[test]
    fn hwnds_need_a_new_build_a_live_window_its_owner_and_the_affinity() {
        const BIG: u64 = 0xFFFF_FFFF_8000_1234;
        let found = |pid, affinity| Some(HwndState { pid, affinity });
        let state = |h: u64| match h {
            0x1234 | BIG => found(77, Some(WDA_EXCLUDEFROMCAPTURE)),
            0x2000 => found(78, Some(WDA_EXCLUDEFROMCAPTURE)),
            0x3000 => found(77, Some(1)), // WDA_MONITOR
            0x4000 => found(77, None),
            _ => None,
        };
        let build = Some(19045);
        assert_eq!(
            check_hwnds(&[hwnd(0x1234, 77), hwnd(BIG, 77)], None, build, state),
            Ok(())
        );
        assert_eq!(
            check_hwnds(&[hwnd(0x1234, 77)], Some(0x9999), build, state),
            Ok(())
        );
        assert_eq!(
            check_hwnds(&[hwnd(0x1234, 77)], None, Some(MIN_WINDOWS_BUILD), state),
            Ok(())
        );
        assert_eq!(
            check_hwnds(&[hwnd(0x5000, 77)], None, build, state),
            Err(stale(hwnd(0x5000, 77), GONE))
        );
        assert_eq!(
            check_hwnds(&[hwnd(0x1234, 77), hwnd(0x2000, 77)], None, build, state),
            Err(stale(hwnd(0x2000, 77), OWNER_MISMATCH))
        );
        assert_eq!(
            check_hwnds(&[hwnd(0x3000, 77)], None, build, state),
            Err(stale(hwnd(0x3000, 77), AFFINITY_NOT_SET))
        );
        assert_eq!(
            check_hwnds(&[hwnd(0x4000, 77)], None, build, state),
            Err(stale(hwnd(0x4000, 77), AFFINITY_NOT_SET))
        );
        // The OS comes first: before 2004 no window can be kept out.
        assert_eq!(
            check_hwnds(&[hwnd(0x1234, 77)], None, Some(18363), |_| panic!(
                "looked up"
            )),
            Err(ExclusionError::Unavailable {
                reason: WINDOWS_BUILD_TOO_OLD
            })
        );
        assert_eq!(
            check_hwnds(&[hwnd(0x1234, 77)], None, None, |_| panic!("looked up")),
            Err(ExclusionError::Unavailable {
                reason: WINDOWS_BUILD_UNKNOWN
            })
        );
        let mac_identity = mac(0x1234, 77);
        assert_eq!(
            check_hwnds(
                &[hwnd(0x1234, 77), mac_identity.clone()],
                None,
                build,
                |_| panic!("looked up")
            ),
            Err(stale(mac_identity, WRONG_PLATFORM_IDENTITY))
        );
    }

    #[test]
    fn a_target_among_the_hwnds_is_refused_before_any_lookup() {
        let check = |set: &[ExcludedWindow], target| {
            check_hwnds(set, Some(target), Some(22631), |_| panic!("looked up"))
        };
        assert_eq!(
            check(&[hwnd(0x0001_2345, 9)], 0x0001_2345),
            Err(ExclusionError::TargetExcluded)
        );
        // The same window with its sign-extended upper half: still the target.
        assert_eq!(
            check(&[hwnd(0xFFFF_FFFF_8001_2345, 9)], 0x8001_2345),
            Err(ExclusionError::TargetExcluded)
        );
    }

    #[test]
    fn errors_say_what_happened_in_bounded_words() {
        let cases = [
            (
                ExclusionError::Unavailable {
                    reason: UNSUPPORTED_PLATFORM,
                },
                "screenshot exclusion is unavailable (unsupported-platform)",
            ),
            (
                stale(mac(31088, 52043), NOT_LISTED),
                "excluded window 31088 of process 52043 is stale (not-listed)",
            ),
            (
                stale(hwnd(u64::MAX, 4), AFFINITY_NOT_SET),
                "excluded HWND 18446744073709551615 of process 4 is stale (affinity-not-set)",
            ),
            (
                ExclusionError::TargetExcluded,
                "the window asked for is excluded from screenshots",
            ),
            (
                ExclusionError::Withdrawn,
                "the screenshot was withdrawn before encoding",
            ),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text);
            // Callers find it in the anyhow chain, context or not.
            let wrapped = anyhow::Error::from(error.clone()).context("screenshot");
            assert_eq!(wrapped.downcast_ref::<ExclusionError>(), Some(&error));
        }
    }
}
