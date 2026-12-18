//! Installs a recurring `maintain --unattended` run:
//! a systemd user timer (Linux, WSL with systemd), a launchd agent (macOS),
//! or a Windows Task Scheduler job (WSL without systemd).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::platform::{Os, Platform};

pub const LAUNCHD_LABEL: &str = "com.github.rsstdd.maintain";
const TASK_NAME: &str = "maintain";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Frequency {
    Daily,
    #[default]
    Weekly,
    Monthly,
}

impl Frequency {
    pub fn name(self) -> &'static str {
        match self {
            Frequency::Daily => "daily",
            Frequency::Weekly => "weekly",
            Frequency::Monthly => "monthly",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Systemd,
    Launchd,
    TaskScheduler,
}

pub fn backend(p: &Platform) -> Option<Backend> {
    match p.os {
        Os::Mac => Some(Backend::Launchd),
        Os::Linux if p.systemd => Some(Backend::Systemd),
        Os::Linux if p.wsl => Some(Backend::TaskScheduler),
        _ => None,
    }
}

// ---------------------------------------------------------------- rendering

/// systemd needs `%` doubled and quotes/backslashes escaped inside a quoted value.
fn systemd_quote(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    )
}

pub fn systemd_service(exe: &Path, path_env: &str) -> String {
    format!(
        "[Unit]\n\
         Description=maintain: update packages, clean up, check system health\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         Environment={}\n\
         ExecStart={} --unattended\n\
         Nice=10\n\
         IOSchedulingClass=idle\n",
        systemd_quote(&format!("PATH={path_env}")),
        systemd_quote(&exe.to_string_lossy()),
    )
}

pub fn systemd_timer(freq: Frequency) -> String {
    let calendar = match freq {
        Frequency::Daily => "*-*-* 10:00:00",
        Frequency::Weekly => "Sun *-*-* 10:00:00",
        Frequency::Monthly => "*-*-01 10:00:00",
    };
    format!(
        "[Unit]\n\
         Description=Run maintain {}\n\
         \n\
         [Timer]\n\
         OnCalendar={calendar}\n\
         Persistent=true\n\
         RandomizedDelaySec=1h\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n",
        freq.name()
    )
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn launchd_plist(exe: &Path, path_env: &str, log: &Path, freq: Frequency) -> String {
    let when = match freq {
        Frequency::Daily => "",
        Frequency::Weekly => "<key>Weekday</key><integer>0</integer>",
        Frequency::Monthly => "<key>Day</key><integer>1</integer>",
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>--unattended</string></array>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>{}</string></dict>
  <key>StartCalendarInterval</key>
  <dict>{when}<key>Hour</key><integer>10</integer><key>Minute</key><integer>0</integer></dict>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
  <key>ProcessType</key><string>Background</string>
  <key>LowPriorityIO</key><true/>
</dict>
</plist>
"#,
        xml(&exe.to_string_lossy()),
        xml(path_env),
        log = xml(&log.to_string_lossy()),
    )
}

pub fn schtasks_create_args(freq: Frequency, distro: &str, exe: &Path) -> Vec<String> {
    let mut args: Vec<String> = ["/Create", "/F", "/TN", TASK_NAME, "/ST", "10:00"]
        .map(String::from)
        .to_vec();
    match freq {
        Frequency::Daily => args.extend(["/SC", "DAILY"].map(String::from)),
        Frequency::Weekly => args.extend(["/SC", "WEEKLY", "/D", "SUN"].map(String::from)),
        Frequency::Monthly => args.extend(["/SC", "MONTHLY", "/D", "1"].map(String::from)),
    }
    args.push("/TR".into());
    args.push(format!(
        "wsl.exe -d \"{distro}\" -- \"{}\" --unattended",
        exe.to_string_lossy()
    ));
    args
}

// ---------------------------------------------------------------- paths

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_string())
}

fn systemd_dir() -> Result<PathBuf, String> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => home()?.join(".config"),
    };
    Ok(base.join("systemd").join("user"))
}

fn plist_path() -> Result<PathBuf, String> {
    Ok(home()?
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist")))
}

// ---------------------------------------------------------------- actions

fn run(program: &str, args: &[&str]) -> Result<(), String> {
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|e| format!("{program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "`{program} {}` exited with {status}",
            args.join(" ")
        ))
    }
}

fn write(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    fs::write(path, contents).map_err(|e| format!("{}: {e}", path.display()))?;
    println!("wrote {}", path.display());
    Ok(())
}

pub struct InstallOptions<'a> {
    pub freq: Frequency,
    pub exe: &'a Path,
    pub path_env: &'a str,
    pub log: &'a Path,
    /// Print what would be written/run instead of doing it.
    pub print: bool,
}

pub fn install(p: &Platform, o: &InstallOptions) -> Result<(), String> {
    let b = backend(p).ok_or("no supported scheduler on this system")?;
    match b {
        Backend::Systemd => {
            let dir = systemd_dir()?;
            let service = systemd_service(o.exe, o.path_env);
            let timer = systemd_timer(o.freq);
            if o.print {
                println!(
                    "# {}\n{service}\n# {}\n{timer}",
                    dir.join("maintain.service").display(),
                    dir.join("maintain.timer").display()
                );
                return Ok(());
            }
            write(&dir.join("maintain.service"), &service)?;
            write(&dir.join("maintain.timer"), &timer)?;
            run("systemctl", &["--user", "daemon-reload"])?;
            run(
                "systemctl",
                &["--user", "enable", "--now", "maintain.timer"],
            )?;
            if p.wsl {
                println!("Note: the timer only fires while this WSL distro is running.");
            } else {
                println!(
                    "Note: user timers only run while you're logged in, unless you run `loginctl enable-linger`."
                );
            }
        }
        Backend::Launchd => {
            let path = plist_path()?;
            let plist = launchd_plist(o.exe, o.path_env, o.log, o.freq);
            if o.print {
                println!("# {}\n{plist}", path.display());
                return Ok(());
            }
            write(&path, &plist)?;
            let uid = crate::sys::uid().ok_or("could not read uid")?;
            let domain = format!("gui/{uid}");
            // Replace an older copy if one is loaded.
            let _ = Command::new("launchctl")
                .args(["bootout", &format!("{domain}/{LAUNCHD_LABEL}")])
                .status();
            run(
                "launchctl",
                &["bootstrap", &domain, &path.to_string_lossy()],
            )?;
        }
        Backend::TaskScheduler => {
            let distro =
                std::env::var("WSL_DISTRO_NAME").map_err(|_| "WSL_DISTRO_NAME is not set")?;
            let args = schtasks_create_args(o.freq, &distro, o.exe);
            if o.print {
                println!("schtasks.exe {}", crate::runner::display(&args));
                return Ok(());
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            run(&crate::sys::win(crate::sys::SCHTASKS), &refs)?;
        }
    }
    println!(
        "Scheduled `{} --unattended` to run {}.",
        o.exe.display(),
        o.freq.name()
    );
    Ok(())
}

pub fn remove(p: &Platform) -> Result<(), String> {
    match backend(p).ok_or("no supported scheduler on this system")? {
        Backend::Systemd => {
            let dir = systemd_dir()?;
            let _ = Command::new("systemctl")
                .args(["--user", "disable", "--now", "maintain.timer"])
                .status();
            for f in ["maintain.timer", "maintain.service"] {
                let _ = fs::remove_file(dir.join(f));
            }
            run("systemctl", &["--user", "daemon-reload"])?;
        }
        Backend::Launchd => {
            let uid = crate::sys::uid().ok_or("could not read uid")?;
            let _ = Command::new("launchctl")
                .args(["bootout", &format!("gui/{uid}/{LAUNCHD_LABEL}")])
                .status();
            let _ = fs::remove_file(plist_path()?);
        }
        Backend::TaskScheduler => run(
            &crate::sys::win(crate::sys::SCHTASKS),
            &["/Delete", "/F", "/TN", TASK_NAME],
        )?,
    }
    println!("Schedule removed.");
    Ok(())
}

pub fn is_installed(p: &Platform) -> bool {
    match backend(p) {
        Some(Backend::Systemd) => systemd_dir().is_ok_and(|d| d.join("maintain.timer").exists()),
        Some(Backend::Launchd) => plist_path().is_ok_and(|p| p.exists()),
        Some(Backend::TaskScheduler) => crate::sys::succeeds(
            &crate::sys::win(crate::sys::SCHTASKS),
            &["/Query", "/TN", TASK_NAME],
        ),
        None => false,
    }
}

/// Prints whether a schedule is installed and when it runs next.
pub fn status(p: &Platform) -> Result<(), String> {
    let Some(b) = backend(p) else {
        println!("No supported scheduler on this system.");
        return Ok(());
    };
    if !is_installed(p) {
        println!("Not scheduled. Run `maintain schedule install`.");
        return Ok(());
    }
    match b {
        Backend::Systemd => {
            let _ = Command::new("systemctl")
                .args(["--user", "list-timers", "maintain.timer", "--no-pager"])
                .status();
        }
        Backend::Launchd => {
            let uid = crate::sys::uid().unwrap_or_default();
            println!("Installed: {}", plist_path()?.display());
            let _ = Command::new("launchctl")
                .args(["print", &format!("gui/{uid}/{LAUNCHD_LABEL}")])
                .status();
        }
        Backend::TaskScheduler => {
            let _ = Command::new(crate::sys::win(crate::sys::SCHTASKS))
                .args(["/Query", "/TN", TASK_NAME, "/FO", "LIST"])
                .status();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backends() {
        assert_eq!(backend(&Platform::test_mac()), Some(Backend::Launchd));
        let mut wsl = Platform::test_linux("ID=ubuntu", true);
        assert_eq!(backend(&wsl), Some(Backend::Systemd));
        wsl.systemd = false;
        assert_eq!(backend(&wsl), Some(Backend::TaskScheduler));
        let mut plain = Platform::test_linux("ID=ubuntu", false);
        plain.systemd = false;
        assert_eq!(backend(&plain), None);
    }

    #[test]
    fn service_escapes_path() {
        let s = systemd_service(
            Path::new("/home/u/.cargo/bin/maintain"),
            "/usr/bin:/mnt/c/Program Files/x:/odd%dir",
        );
        assert!(s.contains("Environment=\"PATH=/usr/bin:/mnt/c/Program Files/x:/odd%%dir\""));
        assert!(s.contains("ExecStart=\"/home/u/.cargo/bin/maintain\" --unattended"));
        assert!(s.contains("Type=oneshot"));
    }

    #[test]
    fn timers() {
        assert!(systemd_timer(Frequency::Weekly).contains("OnCalendar=Sun *-*-* 10:00:00"));
        assert!(systemd_timer(Frequency::Daily).contains("OnCalendar=*-*-* 10:00:00"));
        assert!(systemd_timer(Frequency::Monthly).contains("OnCalendar=*-*-01 10:00:00"));
        assert!(systemd_timer(Frequency::Weekly).contains("Persistent=true"));
    }

    #[test]
    fn plist() {
        let p = launchd_plist(
            Path::new("/opt/homebrew/bin/maintain"),
            "/opt/homebrew/bin:/usr/bin",
            Path::new("/Users/u/.local/state/maintain/launchd.log"),
            Frequency::Weekly,
        );
        assert!(p.contains("<key>Weekday</key><integer>0</integer>"));
        assert!(
            p.contains("<string>/opt/homebrew/bin/maintain</string><string>--unattended</string>")
        );
        assert!(p.contains("<string>/opt/homebrew/bin:/usr/bin</string>"));
        assert!(
            !launchd_plist(Path::new("/m"), "", Path::new("/l"), Frequency::Daily)
                .contains("Weekday")
        );
        assert_eq!(xml("a<b&\"c\">"), "a&lt;b&amp;&quot;c&quot;&gt;");
    }

    #[test]
    fn schtasks() {
        let a = schtasks_create_args(
            Frequency::Weekly,
            "Ubuntu",
            Path::new("/home/u/.cargo/bin/maintain"),
        );
        let s = a.join(" ");
        assert!(s.contains("/SC WEEKLY /D SUN"));
        assert_eq!(
            a.last().unwrap(),
            "wsl.exe -d \"Ubuntu\" -- \"/home/u/.cargo/bin/maintain\" --unattended"
        );
        let m = schtasks_create_args(Frequency::Monthly, "Ubuntu", Path::new("/m")).join(" ");
        assert!(m.contains("/SC MONTHLY /D 1"));
    }
}
