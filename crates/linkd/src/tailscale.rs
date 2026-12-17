//! This machine on its tailnet: its Tailscale IPv4 and
//! MagicDNS name, and who owns another tailnet address.

use std::net::Ipv4Addr;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;

const BINARIES: &[&str] = &[
    "tailscale",
    "/usr/bin/tailscale",
    "/usr/local/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "C:\\Program Files\\Tailscale\\tailscale.exe",
];
const TIMEOUT: Duration = Duration::from_secs(3);
/// For `detect`, which nobody waits for: a Mac busy locking its screen took 2.94 s to answer.
const STATUS_TIMEOUT: Duration = Duration::from_secs(8);
/// This many checks in a row without an answer, and Tailscale counts as down.
const MISSES: u32 = 3;

#[cfg(test)]
thread_local! {
    /// How many times this thread ran detect(): tests check that a request never does.
    pub static DETECTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tailnet {
    pub address: String,
    pub dns_name: Option<String>,
}

/// Tailscale hands out IPv4 addresses from the CGNAT range 100.64.0.0/10.
pub fn is_tailscale_ipv4(address: &str) -> bool {
    address.parse::<Ipv4Addr>().is_ok_and(|ip| {
        let [a, b, ..] = ip.octets();
        a == 100 && (64..=127).contains(&b)
    })
}

/// What came of running the CLI.
enum Ran {
    Said(String),
    /// Not there, or it failed.
    Failed,
    TimedOut,
}

/// The CLI was there and didn't answer in time: neither up nor down (realtimex-link#18).
#[derive(Debug, PartialEq)]
pub struct NoAnswer;

async fn run(binary: &str, args: &[&str], timeout: Duration) -> Ran {
    // util::tokio_command: no console window flashing up every minute on Windows.
    let mut command = crate::util::tokio_command(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(timeout, command.output()).await {
        Err(_) => Ran::TimedOut,
        Ok(Ok(output)) if output.status.success() => {
            Ran::Said(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(_) => Ran::Failed,
    }
}

/// What to go by after a check: its answer, or the last `known` one while only a few checks in a
/// row (`misses`) had none. One slow answer used to count as down and ended every live view.
pub fn settle(
    known: Option<Tailnet>,
    answer: Result<Option<Tailnet>, NoAnswer>,
    misses: &mut u32,
) -> Option<Tailnet> {
    match answer {
        Ok(tailnet) => {
            *misses = 0;
            tailnet
        }
        Err(NoAnswer) => {
            *misses = misses.saturating_add(1);
            known.filter(|_| *misses < MISSES)
        }
    }
}

/// The address from `tailscale status --json`, or None when it is not running there.
pub fn parse_status(output: &str) -> Option<Option<Tailnet>> {
    let status: Value = serde_json::from_str(output).ok()?;
    let me = status.get("Self");
    let address = me
        .and_then(|s| s.get("TailscaleIPs"))
        .and_then(Value::as_array)
        .and_then(|ips| {
            ips.iter()
                .filter_map(Value::as_str)
                .find(|ip| is_tailscale_ipv4(ip))
        });
    if status.get("BackendState").and_then(Value::as_str) != Some("Running") || address.is_none() {
        return Some(None);
    }
    let dns_name = me
        .and_then(|s| s.get("DNSName"))
        .and_then(Value::as_str)
        .map(|name| name.trim_end_matches('.').to_string())
        .filter(|name| !name.is_empty());
    Some(Some(Tailnet {
        address: address.unwrap_or_default().to_string(),
        dns_name,
    }))
}

/// The CLI is asked first because on macOS the address does not show among the interfaces.
///
/// Without the CLI, only an interface Tailscale itself made counts: an address in 100.64.0.0/10
/// alone is not enough, since mobile carriers and ISPs hand out the same range (CGNAT), and their
/// other customers must not reach this computer's sign-in.
pub async fn detect() -> Result<Option<Tailnet>, NoAnswer> {
    #[cfg(test)]
    DETECTS.with(|count| count.set(count.get() + 1));
    let mut timed_out = false;
    for binary in BINARIES {
        let args = ["status", "--json", "--self=true", "--peers=false"];
        match run(binary, &args, STATUS_TIMEOUT).await {
            Ran::Said(output) => {
                if let Some(found) = parse_status(&output) {
                    return Ok(found);
                }
            }
            Ran::Failed => {}
            Ran::TimedOut => timed_out = true,
        }
    }
    let found = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .find_map(|interface| {
            let ip = interface.ip().to_string();
            (!interface.is_loopback()
                && is_tailscale_ipv4(&ip)
                && is_tailscale_interface(std::env::consts::OS, &interface.name))
            .then_some(Tailnet {
                address: ip,
                dns_name: None,
            })
        });
    if found.is_none() && timed_out {
        return Err(NoAnswer);
    }
    Ok(found)
}

/// An interface Tailscale makes: `tailscale0` (and other `tailscale*`) on Linux, the adapter
/// named "Tailscale" on Windows (if-addrs gives its friendly name). None on macOS, where the
/// address isn't on an interface of its own name: there the CLI decides, or Link doesn't listen.
pub fn is_tailscale_interface(os: &str, name: &str) -> bool {
    match os {
        "linux" => name.starts_with("tailscale"),
        "windows" => name == "Tailscale",
        _ => false,
    }
}

/// The Tailscale login of whoever owns `address` (e.g. "linh@example.com"), or None.
pub async fn login_of(address: &str) -> Option<String> {
    if !is_tailscale_ipv4(address) {
        return None;
    }
    for binary in BINARIES {
        let Ran::Said(output) = run(binary, &["whois", "--json", address], TIMEOUT).await else {
            continue;
        };
        let Ok(whois) = serde_json::from_str::<Value>(&output) else {
            continue;
        };
        let login = whois
            .pointer("/UserProfile/LoginName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        return (!login.is_empty() && login != "tagged-devices").then(|| login.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_cli_status() {
        assert!(is_tailscale_ipv4("100.73.10.20"));
        assert!(!is_tailscale_ipv4("100.128.0.1"));
        assert!(!is_tailscale_ipv4("fd7a::1"));
        let running = r#"{"BackendState":"Running","Self":{"TailscaleIPs":["fd7a:115c::1","100.64.0.5"],"DNSName":"mac.tail.ts.net."}}"#;
        assert_eq!(
            parse_status(running),
            Some(Some(Tailnet {
                address: "100.64.0.5".into(),
                dns_name: Some("mac.tail.ts.net".into())
            }))
        );
        assert_eq!(
            parse_status(r#"{"BackendState":"Stopped","Self":{}}"#),
            Some(None)
        );
        assert_eq!(parse_status("not json"), None);
    }

    #[test]
    fn a_slow_answer_is_not_tailscale_being_down() {
        let up = Some(Tailnet { address: "100.64.0.5".into(), dns_name: None });
        let mut misses = 0;
        for _ in 1..MISSES {
            assert_eq!(settle(up.clone(), Err(NoAnswer), &mut misses), up);
        }
        // An answer starts the count again.
        assert_eq!(settle(up.clone(), Ok(up.clone()), &mut misses), up);
        assert_eq!(settle(up.clone(), Err(NoAnswer), &mut misses), up);
        // It said it is down: at once.
        assert_eq!(settle(up.clone(), Ok(None), &mut misses), None);
        // Nothing known, nothing kept; and not forever.
        assert_eq!(settle(None, Err(NoAnswer), &mut misses), None);
        misses = MISSES - 1;
        assert_eq!(settle(up, Err(NoAnswer), &mut misses), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cli_that_hangs_is_told_from_one_that_fails() {
        let ms = Duration::from_millis;
        assert!(matches!(run("sleep", &["5"], ms(100)).await, Ran::TimedOut));
        assert!(matches!(run("false", &[], ms(5000)).await, Ran::Failed));
        assert!(matches!(run("no-such-cli-18", &[], ms(5000)).await, Ran::Failed));
        assert!(matches!(run("echo", &["hi"], ms(5000)).await, Ran::Said(said) if said == "hi\n"));
    }

    #[test]
    fn only_tailscales_own_interface_without_the_cli() {
        assert!(is_tailscale_interface("linux", "tailscale0"));
        assert!(!is_tailscale_interface("linux", "wwan0"));
        assert!(!is_tailscale_interface("linux", "eth0"));
        assert!(is_tailscale_interface("windows", "Tailscale"));
        assert!(!is_tailscale_interface("windows", "Cellular"));
        assert!(!is_tailscale_interface("windows", "Ethernet 2"));
        assert!(!is_tailscale_interface("macos", "utun4"));
        assert!(!is_tailscale_interface("macos", "tailscale0"));
    }
}
