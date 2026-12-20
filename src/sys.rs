//! Small wrappers around system commands, and the checks that decide what may
//! run as root.

use std::path::{Path, PathBuf};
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

/// Runs a health probe that must emit its completion marker before its output
/// can be treated as a complete result.
pub fn probe(program: &str, args: &[&str], marker: &str) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not start {program}: {e}"))?;
    check_probe_output(
        program,
        output.status.code().unwrap_or(-1),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
        marker,
    )
}

fn check_probe_output(
    program: &str,
    exit_code: i32,
    stdout: &str,
    stderr: &str,
    marker: &str,
) -> Result<String, String> {
    if exit_code != 0 {
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("{program} exited with code {exit_code}")
        } else {
            format!(
                "{program} exited with code {exit_code}: {}",
                sanitize(detail)
            )
        });
    }
    if !stdout.lines().any(|line| line.trim() == marker) {
        return Err(format!("{program} returned incomplete output"));
    }
    Ok(stdout.to_string())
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

/// Why a path's owner and mode make it unfit to run as root, if they do.
/// Symlinks are judged by owner only: their own mode bits mean nothing.
fn untrusted_reason(uid: u32, mode: u32, symlink: bool) -> Option<String> {
    if uid != 0 {
        Some(format!("is owned by uid {uid}, not root"))
    } else if !symlink && mode & 0o022 != 0 {
        Some(format!(
            "is writable by non-root users (mode {:o})",
            mode & 0o7777
        ))
    } else {
        None
    }
}

/// `Ok(path)` if `path`, the file it resolves to, and every directory above
/// either are owned by root and writable only by root. Only such programs are
/// ever run through sudo, so nothing the user account can write decides what
/// runs as root.
#[cfg(unix)]
pub fn trusted_root_path(path: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt;
    if !path.is_absolute() {
        return Err(format!("{} is not an absolute path", path.display()));
    }
    let real = std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    for p in path.ancestors().chain(real.ancestors()) {
        let md = std::fs::symlink_metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
        if let Some(why) = untrusted_reason(md.uid(), md.mode(), md.file_type().is_symlink()) {
            return Err(format!("{} {why}", p.display()));
        }
    }
    Ok(path.to_path_buf())
}

#[cfg(not(unix))]
pub fn trusted_root_path(path: &Path) -> Result<PathBuf, String> {
    Err(format!(
        "{}: can't check ownership on this OS",
        path.display()
    ))
}

/// `sudo` itself, from a root-owned directory only: a fake `sudo` earlier on
/// PATH could otherwise capture the password.
pub fn sudo_path() -> Option<&'static Path> {
    static SUDO: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    SUDO.get_or_init(|| crate::locate::find_trusted("sudo").ok())
        .as_deref()
}

/// The sudo program to run; `sudo_path` should be checked first, so the
/// fallback only shows up in dry runs on machines without sudo.
pub fn sudo_program() -> String {
    sudo_path().map_or_else(
        || "/usr/bin/sudo".into(),
        |p| p.to_string_lossy().into_owned(),
    )
}

/// Asks for the sudo password once, interactively.
pub fn sudo_validate() -> bool {
    sudo_path().is_some()
        && Command::new(sudo_program())
            .arg("-v")
            .status()
            .is_ok_and(|s| s.success())
}

/// True if sudo would run exactly `argv` without asking for a password
/// (a cached ticket or a NOPASSWD sudoers rule).
pub fn sudo_allows(argv: &[String]) -> bool {
    let mut args = vec!["-n", "-l"];
    args.extend(argv.iter().map(String::as_str));
    sudo_path().is_some() && succeeds(&sudo_program(), &args)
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
                    succeeds(&sudo_program(), &["-n", "-v"]);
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

/// Programs under `C:\\Windows\\System32`, which only Windows admins can write.
pub const POWERSHELL: &str = "WindowsPowerShell/v1.0/powershell.exe";
pub const WSL: &str = "wsl.exe";
pub const SCHTASKS: &str = "schtasks.exe";

/// Mount points of Windows drives in `/proc/mounts` (WSL mounts them over 9p
/// with `aname=drvfs`, or as `drvfs`), `/mnt/c` first.
pub fn parse_windows_mounts(mounts: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = mounts
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (_, point, fstype, opts) = (f.next()?, f.next()?, f.next()?, f.next()?);
            (fstype == "drvfs" || opts.split([',', ';']).any(|o| o == "aname=drvfs"))
                .then(|| PathBuf::from(point.replace("\\040", " ")))
        })
        .collect();
    out.sort_by_key(|p| p != Path::new("/mnt/c"));
    out
}

/// `C:\\Windows\\System32` as seen from WSL.
fn windows_system32() -> Option<&'static Path> {
    static DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
        parse_windows_mounts(&mounts)
            .into_iter()
            .map(|m| m.join("Windows/System32"))
            .find(|d| d.is_dir())
    })
    .as_deref()
}

/// A Windows system program at its fixed path, never looked up on PATH, where
/// any folder the Windows user can write could stand in for it.
pub fn windows_exe(rel: &str) -> Option<PathBuf> {
    windows_system32()
        .map(|d| d.join(rel))
        .filter(|p| p.is_file())
}

/// `windows_exe` as a program name to run; a path that won't start if Windows
/// isn't reachable, so callers just see the command fail.
pub fn win(rel: &str) -> String {
    windows_exe(rel).map_or_else(
        || format!("/mnt/c/Windows/System32/{rel}"),
        |p| p.to_string_lossy().into_owned(),
    )
}

/// Replaces control characters (escape sequences, carriage returns, bells,
/// C1 controls) with `?`, so text that came from other programs, such as
/// process, container or app names, can't drive the terminal. Newlines and
/// tabs are kept.
pub fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '?'
            } else {
                c
            }
        })
        .collect()
}

/// Command output made safe to print: carriage returns (progress bars)
/// become line breaks, ANSI escape sequences are dropped, and any other
/// control character is replaced as in [`sanitize`].
pub fn sanitize_log(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                // CSI: ESC [ params final-byte; OSC: ESC ] ... BEL or ESC \.
                match chars.peek() {
                    Some('[') => {
                        chars.next();
                        for n in chars.by_ref() {
                            if ('\u{40}'..='\u{7e}').contains(&n) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        chars.next();
                        while let Some(n) = chars.next() {
                            if n == '\u{7}' || (n == '\u{1b}' && chars.next_if_eq(&'\\').is_some())
                            {
                                break;
                            }
                        }
                    }
                    _ => {
                        chars.next();
                    }
                }
            }
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            c => out.push(c),
        }
    }
    sanitize(&out)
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
    fn root_trust_rules() {
        assert_eq!(untrusted_reason(0, 0o100755, false), None);
        assert_eq!(untrusted_reason(0, 0o120777, true), None);
        assert!(
            untrusted_reason(1000, 0o100755, false)
                .unwrap()
                .contains("uid 1000")
        );
        assert!(untrusted_reason(0, 0o40775, false).unwrap().contains("775"));
        assert!(
            untrusted_reason(0, 0o41777, false).is_some(),
            "sticky /tmp-style dirs too"
        );
    }

    #[test]
    fn probes_require_success_and_completion_marker() {
        assert_eq!(
            check_probe_output("powershell.exe", 0, "value=1\ncomplete\n", "", "complete").unwrap(),
            "value=1\ncomplete\n"
        );
        assert!(
            check_probe_output("powershell.exe", 0, "value=1\n", "", "complete")
                .unwrap_err()
                .contains("incomplete")
        );
        assert!(
            check_probe_output("powershell.exe", 7, "", "denied\u{1b}", "complete")
                .unwrap_err()
                .contains("code 7: denied?")
        );
    }

    #[test]
    fn probe_reports_program_start_failures() {
        let error =
            probe("maintain-test-command-that-does-not-exist", &[], "complete").unwrap_err();
        assert!(error.contains("could not start"));
    }

    #[cfg(unix)]
    #[test]
    fn probe_accepts_complete_successful_output() {
        let output = probe("sh", &["-c", "printf 'value=1\\ncomplete\\n'"], "complete").unwrap();
        assert_eq!(output, "value=1\ncomplete\n");
    }

    #[cfg(unix)]
    #[test]
    fn trusted_paths() {
        let env = Path::new("/usr/bin/env");
        if env.is_file() {
            match trusted_root_path(env) {
                Ok(_) => {}
                Err(error) => assert!(
                    error.contains("not root") || error.contains("writable by non-root"),
                    "unexpected system path failure: {error}"
                ),
            }
        }
        assert!(trusted_root_path(Path::new("usr/bin/env")).is_err());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("apt-get");
        std::fs::write(&file, "").unwrap();
        let err = trusted_root_path(&file).unwrap_err();
        assert!(err.contains("not root"), "{err}");

        // A link in a user directory to a root-owned program is still untrusted:
        // the user could repoint it.
        let link = dir.path().join("env");
        std::os::unix::fs::symlink("/usr/bin/env", &link).unwrap();
        assert!(trusted_root_path(&link).is_err());
    }

    #[test]
    fn windows_mounts() {
        let mounts = "drivers /usr/lib/wsl/drivers 9p ro,aname=drivers;fmask=222 0 0\n\
            D:\\134 /mnt/d 9p rw,noatime,aname=drvfs;path=D:\\;uid=1000 0 0\n\
            C:\\134 /mnt/c 9p rw,noatime,aname=drvfs;path=C:\\;uid=1000 0 0\n\
            X: /mnt/my\\040drive drvfs rw 0 0\n\
            /dev/sdc / ext4 rw 0 0\n";
        assert_eq!(
            parse_windows_mounts(mounts),
            [
                PathBuf::from("/mnt/c"),
                PathBuf::from("/mnt/d"),
                PathBuf::from("/mnt/my drive")
            ]
        );
    }

    #[test]
    fn sanitizing() {
        assert_eq!(
            sanitize("a\x1b[31mred\x1b[0m\r\x07\u{9b}b"),
            "a?[31mred?[0m???b"
        );
        assert_eq!(sanitize("line\nnext\ttab ’ok’"), "line\nnext\ttab ’ok’");
    }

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

    #[test]
    fn logs_are_made_printable() {
        assert_eq!(sanitize_log("a\r\nb\rc"), "a\nb\nc");
        assert_eq!(sanitize_log("\u{1b}[1;32mok\u{1b}[0m done"), "ok done");
        assert_eq!(sanitize_log("\u{1b}]0;title\u{7}x"), "x");
        assert_eq!(sanitize_log("\u{1b}]8;;http://x\u{1b}\\link"), "link");
        assert_eq!(sanitize_log("bell\u{7}"), "bell?");
    }
}
