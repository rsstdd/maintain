//! Small wrappers around system commands.

use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Runs a command quietly; `Some((exit code, stdout))` if it started.
pub fn output(program: &str, args: &[&str]) -> Option<(i32, String)> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .map(|o| {
            (
                o.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&o.stdout).into_owned(),
            )
        })
}

/// True if the command ran and exited 0.
pub fn succeeds(program: &str, args: &[&str]) -> bool {
    output(program, args).is_some_and(|(code, _)| code == 0)
}

fn id(flag: &str) -> Option<String> {
    output("id", &[flag])
        .filter(|(c, _)| *c == 0)
        .map(|(_, s)| s.trim().to_string())
}

pub fn uid() -> Option<String> {
    id("-u")
}

pub fn user_name() -> Option<String> {
    id("-un")
}

pub fn is_root() -> bool {
    uid().as_deref() == Some("0")
}

pub fn pid_alive(pid: u32) -> bool {
    if std::path::Path::new("/proc/self").exists() {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    } else {
        succeeds("kill", &["-0", &pid.to_string()])
    }
}

/// Asks for the sudo password once, interactively.
pub fn sudo_validate() -> bool {
    Command::new("sudo")
        .arg("-v")
        .status()
        .is_ok_and(|s| s.success())
}

/// True if sudo would run exactly `argv` without asking for a password
/// (a cached ticket or a NOPASSWD sudoers rule).
pub fn sudo_allows(argv: &[String]) -> bool {
    let mut args = vec!["-n", "-l"];
    args.extend(argv.iter().map(String::as_str));
    succeeds("sudo", &args)
}

/// Refreshes the sudo timestamp every minute so long runs don't hit a password
/// prompt part-way through. Stops when dropped.
pub struct SudoKeepAlive {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SudoKeepAlive {
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut ticks = 0u32;
            while !flag.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(1));
                ticks += 1;
                if ticks % 60 == 0 {
                    succeeds("sudo", &["-n", "-v"]);
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for SudoKeepAlive {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// `2m14s`, `12s`, `0.4s`.
pub fn fmt_duration(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0 => format!("{:.1}s", ms as f64 / 1000.0),
        1..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m{:02}s", secs / 60, secs % 60),
        _ => format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60),
    }
}

/// `just now`, `5 minutes ago`, `3 days ago`.
pub fn fmt_ago(secs: i64) -> String {
    let (n, unit) = match secs.max(0) {
        s if s < 60 => return "just now".into(),
        s if s < 3600 => (s / 60, "minute"),
        s if s < 86_400 => (s / 3600, "hour"),
        s => (s / 86_400, "day"),
    };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(400), "0.4s");
        assert_eq!(fmt_duration(12_300), "12s");
        assert_eq!(fmt_duration(134_000), "2m14s");
        assert_eq!(fmt_duration(3_900_000), "1h05m");
    }

    #[test]
    fn ago() {
        assert_eq!(fmt_ago(5), "just now");
        assert_eq!(fmt_ago(60), "1 minute ago");
        assert_eq!(fmt_ago(7200), "2 hours ago");
        assert_eq!(fmt_ago(3 * 86_400 + 5), "3 days ago");
    }
}
