//! Post-run health checks: reboot needed, disk space, failed services,
//! firmware, Time Machine, WSL disk image size, resource use, Windows health
//! (on WSL), and how long since the last run.

use std::path::Path;

use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use serde::{Deserialize, Serialize};

use crate::platform::{Os, Platform};
use crate::sys;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub level: Level,
    pub check: String,
    pub message: String,
}

impl Finding {
    pub fn ok(check: &str, message: impl Into<String>) -> Self {
        Self {
            level: Level::Ok,
            check: sys::sanitize(check),
            message: sys::sanitize(&message.into()),
        }
    }

    pub fn warn(check: &str, message: impl Into<String>) -> Self {
        Self {
            level: Level::Warn,
            check: sys::sanitize(check),
            message: sys::sanitize(&message.into()),
        }
    }

    pub fn is_warn(&self) -> bool {
        self.level == Level::Warn
    }
}

pub struct Settings {
    pub disk_warn_percent: u8,
    pub stale_after_days: u32,
    pub docker_volume_warn: usize,
}

pub fn run_all(p: &Platform, s: &Settings, last_run: Option<Timestamp>) -> Vec<Finding> {
    // The Windows probe takes a few seconds; run it alongside the rest.
    let warn = s.disk_warn_percent;
    let windows = p
        .wsl
        .then(|| std::thread::spawn(move || crate::windows::run(warn)));
    let mut out = Vec::new();
    out.extend(reboot(p));
    out.extend(disk(p, s.disk_warn_percent));
    out.extend(failed_units(p));
    out.extend(firmware(p));
    out.extend(time_machine(p));
    out.extend(wsl_disk_image(p));
    out.extend(docker_volumes(s.docker_volume_warn));
    out.extend(crate::resources::run(p));
    if let Some(windows) = windows {
        match windows.join() {
            Ok(Ok(findings)) => out.extend(findings),
            Ok(Err(error)) => out.push(windows_probe_failure(error)),
            Err(_) => out.push(windows_probe_failure(
                "Windows health check stopped unexpectedly",
            )),
        }
    }
    out.push(last_run_age(last_run, s.stale_after_days, Timestamp::now()));
    out
}

fn windows_probe_failure(error: impl Into<String>) -> Finding {
    Finding::warn(
        "windows health probe",
        format!("could not check Windows health: {}", error.into()),
    )
}

// ---------------------------------------------------------------- reboot

fn reboot(p: &Platform) -> Option<Finding> {
    if p.os != Os::Linux {
        return None;
    }
    let d = p.distro.as_ref()?;
    let restart = if p.wsl {
        "restart WSL (`wsl.exe --shutdown`)"
    } else {
        "reboot"
    };

    let needed: Option<String> = if d.is_any(&["debian", "ubuntu"]) {
        Path::new("/var/run/reboot-required").exists().then(|| {
            let pkgs = std::fs::read_to_string("/var/run/reboot-required.pkgs").unwrap_or_default();
            summarize_list(pkgs.lines())
        })
    } else if d.is_any(&["fedora", "rhel", "centos"]) {
        // `needs-restarting -r` exits 1 when a reboot is needed.
        let (code, _) = sys::output("needs-restarting", &["-r"])?;
        (code == 1).then(String::new)
    } else if d.is_any(&["arch"]) {
        let (_, release) = sys::output("uname", &["-r"])?;
        kernel_replaced(release.trim(), Path::new("/usr/lib/modules")).then(String::new)
    } else {
        return None;
    };

    Some(match needed {
        Some(pkgs) if pkgs.is_empty() => {
            Finding::warn("reboot", format!("{restart} to finish updates"))
        }
        Some(pkgs) => Finding::warn("reboot", format!("{restart} to finish updates ({pkgs})")),
        None => Finding::ok("reboot", "no restart needed"),
    })
}

/// Arch removes the running kernel's modules when it upgrades the kernel.
fn kernel_replaced(running: &str, modules: &Path) -> bool {
    !running.is_empty() && modules.is_dir() && !modules.join(running).exists()
}

fn summarize_list<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let mut items: Vec<&str> = items.map(str::trim).filter(|s| !s.is_empty()).collect();
    items.dedup();
    match items.len() {
        0 => String::new(),
        n if n <= 3 => items.join(", "),
        n => format!("{}, and {} more", items[..3].join(", "), n - 3),
    }
}

// ---------------------------------------------------------------- disk

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskUsage {
    pub mount: String,
    pub percent: u8,
    pub used_kb: u64,
    pub avail_kb: u64,
}

/// Parses `df -P -k` output. Mount points may contain spaces, so columns are
/// read relative to the capacity column (`NN%`).
pub fn parse_df(out: &str) -> Vec<DiskUsage> {
    let mut disks: Vec<DiskUsage> = Vec::new();
    for line in out.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let Some(cap) = cols.iter().position(|c| c.ends_with('%') && c.len() > 1) else {
            continue;
        };
        if cap < 3 || cap + 1 >= cols.len() {
            continue;
        }
        let (Ok(percent), Ok(used_kb), Ok(avail_kb)) = (
            cols[cap].trim_end_matches('%').parse(),
            cols[cap - 2].parse(),
            cols[cap - 1].parse(),
        ) else {
            continue;
        };
        let mount = cols[cap + 1..].join(" ");
        if !disks.iter().any(|d| d.mount == mount) {
            disks.push(DiskUsage {
                mount,
                percent,
                used_kb,
                avail_kb,
            });
        }
    }
    disks
}

fn df(paths: &[&str]) -> Vec<DiskUsage> {
    let mut args = vec!["-P", "-k"];
    args.extend(paths.iter().filter(|p| Path::new(p).exists()));
    // df exits 1 if any path fails but still prints the rest.
    sys::output("df", &args)
        .map(|(_, out)| parse_df(&out))
        .unwrap_or_default()
}

fn gib(kb: u64) -> String {
    format!("{:.1} GiB", kb as f64 / 1_048_576.0)
}

fn disk(p: &Platform, warn_percent: u8) -> Vec<Finding> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut paths = vec!["/", home.as_str()];
    if p.wsl {
        paths.push("/mnt/c");
    }
    df(&paths)
        .into_iter()
        .map(|d| disk_finding(&d, warn_percent))
        .collect()
}

pub fn disk_finding(d: &DiskUsage, warn_percent: u8) -> Finding {
    let msg = format!(
        "{} is {}% full ({} free)",
        d.mount,
        d.percent,
        gib(d.avail_kb)
    );
    if d.percent >= warn_percent {
        Finding::warn("disk", msg)
    } else {
        Finding::ok("disk", msg)
    }
}

// ---------------------------------------------------------------- services

/// Unit names from `systemctl --failed --no-legend --plain`.
pub fn parse_failed_units(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|u| u.contains('.'))
        .map(String::from)
        .collect()
}

fn failed_units(p: &Platform) -> Vec<Finding> {
    if !p.systemd {
        return Vec::new();
    }
    [("system", &[][..]), ("user", &["--user"][..])]
        .into_iter()
        .filter_map(|(scope, extra)| {
            let mut args = vec!["--failed", "--no-legend", "--plain", "--no-pager"];
            args.extend(extra);
            let (_, out) = sys::output("systemctl", &args)?;
            let units = parse_failed_units(&out);
            let check = format!("{scope} services");
            Some(if units.is_empty() {
                Finding::ok(&check, "no failed services")
            } else {
                Finding::warn(
                    &check,
                    format!(
                        "failed: {} (see `systemctl{} --failed`)",
                        summarize_list(units.iter().map(String::as_str)),
                        if scope == "user" { " --user" } else { "" }
                    ),
                )
            })
        })
        .collect()
}

// ---------------------------------------------------------------- firmware

fn firmware(p: &Platform) -> Option<Finding> {
    if p.os != Os::Linux || p.wsl {
        return None;
    }
    // Exit 0: updates available. Exit 2: nothing to do.
    let (code, _) = sys::output(
        "fwupdmgr",
        &[
            "get-updates",
            "--no-unreported-check",
            "--no-metadata-check",
        ],
    )?;
    match code {
        0 => Some(Finding::warn(
            "firmware",
            "firmware updates available (`fwupdmgr update`)",
        )),
        2 => Some(Finding::ok("firmware", "firmware up to date")),
        _ => None,
    }
}

// ---------------------------------------------------------------- Time Machine

/// The backup time from a `tmutil latestbackup` path such as
/// `/Volumes/…/2026-12-10-101530.backup`.
pub fn parse_tm_backup(path: &str) -> Option<DateTime> {
    let name = path.trim().rsplit('/').next()?;
    DateTime::strptime("%Y-%m-%d-%H%M%S", name.get(..17)?).ok()
}

fn time_machine(p: &Platform) -> Option<Finding> {
    if p.os != Os::Mac || !sys::succeeds("tmutil", &["destinationinfo"]) {
        return None; // not a Mac, or Time Machine not set up
    }
    let latest = sys::output("tmutil", &["latestbackup"])
        .and_then(|(_, out)| parse_tm_backup(&out))
        .and_then(|dt| dt.to_zoned_datetime(TimeZone::system()).ok())
        .map(|z| z.timestamp());
    Some(match latest {
        None => Finding::warn("time machine", "no completed Time Machine backup found"),
        Some(ts) => {
            let age = Timestamp::now().as_second() - ts.as_second();
            let msg = format!("last Time Machine backup {}", sys::fmt_ago(age));
            if age > 7 * 86_400 {
                Finding::warn("time machine", msg)
            } else {
                Finding::ok("time machine", msg)
            }
        }
    })
}

// ---------------------------------------------------------------- WSL disk image

fn wsl_disk_image(p: &Platform) -> Option<Finding> {
    if !p.wsl {
        return None;
    }
    let distro = std::env::var("WSL_DISTRO_NAME").ok()?;
    let script = format!(
        "$d = '{}'; \
         Get-ChildItem HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Lxss | \
         ForEach-Object {{ Get-ItemProperty $_.PSPath }} | \
         Where-Object {{ $_.DistributionName -eq $d }} | \
         ForEach-Object {{ (Get-Item -LiteralPath (Join-Path ($_.BasePath -replace '^\\\\\\\\\\?\\\\','') 'ext4.vhdx')).Length }}",
        distro.replace('\'', "''")
    );
    let (code, out) = sys::output(
        &sys::win(sys::POWERSHELL),
        &["-NoProfile", "-NonInteractive", "-Command", &script],
    )?;
    let vhdx: u64 = out.trim().parse().ok().filter(|_| code == 0)?;
    let used_kb = df(&["/"]).first()?.used_kb;
    Some(vhdx_finding(vhdx, used_kb * 1024))
}

/// The WSL disk image grows but never shrinks on its own.
pub fn vhdx_finding(vhdx_bytes: u64, used_bytes: u64) -> Finding {
    let gib = |b: u64| format!("{:.1} GiB", b as f64 / 1_073_741_824.0);
    let wasted = vhdx_bytes.saturating_sub(used_bytes);
    let msg = format!(
        "WSL disk image is {} for {} of data",
        gib(vhdx_bytes),
        gib(used_bytes)
    );
    if vhdx_bytes as f64 > used_bytes as f64 * 1.5 && wasted > 10 * 1_073_741_824 {
        Finding::warn(
            "wsl disk",
            format!(
                "{msg}; about {} could be reclaimed by compacting it (`wsl.exe --shutdown`, then `Optimize-VHD` or diskpart `compact vdisk`)",
                gib(wasted)
            ),
        )
    } else {
        Finding::ok("wsl disk", msg)
    }
}

// ---------------------------------------------------------------- Docker volumes

/// Anonymous volumes (64-hex names) in `docker volume ls -q --filter dangling=true`
/// output. Named volumes are left out: they're usually deliberate.
pub fn count_anonymous_volumes(out: &str) -> usize {
    out.lines()
        .map(str::trim)
        .filter(|n| n.len() == 64 && n.chars().all(|c| c.is_ascii_hexdigit()))
        .count()
}

/// Unused anonymous volumes pile up when containers that declare a volume
/// (Postgres, MySQL, …) are removed with `docker rm` instead of `docker rm -v`.
/// maintain never deletes volumes itself, since they can hold data.
pub fn docker_volume_finding(unused: usize, warn_at: usize) -> Finding {
    if unused >= warn_at {
        Finding::warn(
            "docker volumes",
            format!(
                "{unused} unused anonymous Docker volumes; check nothing needs them, then `docker volume prune`. Something is likely removing containers without `-v`"
            ),
        )
    } else {
        Finding::ok(
            "docker volumes",
            format!("{unused} unused anonymous Docker volumes"),
        )
    }
}

fn docker_volumes(warn_at: usize) -> Option<Finding> {
    // Skip quietly if Docker isn't installed or the daemon isn't running.
    let (code, out) = sys::output(
        "docker",
        &["volume", "ls", "-q", "--filter", "dangling=true"],
    )?;
    (code == 0).then(|| docker_volume_finding(count_anonymous_volumes(&out), warn_at))
}

// ---------------------------------------------------------------- last run

pub fn last_run_age(last: Option<Timestamp>, stale_days: u32, now: Timestamp) -> Finding {
    match last {
        None => Finding::ok("last run", "no previous runs recorded"),
        Some(ts) => {
            let age = now.as_second() - ts.as_second();
            let msg = format!("last run {}", sys::fmt_ago(age));
            if age > i64::from(stale_days) * 86_400 {
                Finding::warn("last run", format!("{msg}; is the schedule running?"))
            } else {
                Finding::ok("last run", msg)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn findings_are_sanitized() {
        let f = Finding::warn("containers", "running: \x1b]0;owned\x07evil");
        assert_eq!(f.message, "running: ?]0;owned?evil");
    }

    #[test]
    fn windows_probe_failures_are_warnings() {
        let finding = windows_probe_failure("returned incomplete output");
        assert!(finding.is_warn());
        assert_eq!(finding.check, "windows health probe");
        assert!(finding.message.contains("incomplete output"));
    }

    #[test]
    fn df_parsing() {
        let out = "\
Filesystem     1024-blocks       Used Available Capacity Mounted on
/dev/sdd        1055762868  965650380  36409016      97% /
C:\\             1997042684 1265421584 731621100      64% /mnt/c
/dev/sdd        1055762868  965650380  36409016      97% /
/dev/disk3s5     494384795  300000000 150000000      67% /System/Volumes/My Data
";
        let d = parse_df(out);
        assert_eq!(d.len(), 3);
        assert_eq!(d[0].mount, "/");
        assert_eq!(
            (d[0].percent, d[0].used_kb, d[0].avail_kb),
            (97, 965650380, 36409016)
        );
        assert_eq!(d[1].mount, "/mnt/c");
        assert_eq!(d[2].mount, "/System/Volumes/My Data");
        assert!(disk_finding(&d[0], 85).is_warn());
        assert!(!disk_finding(&d[1], 85).is_warn());
        assert!(disk_finding(&d[0], 85).message.contains("34.7 GiB free"));
    }

    #[test]
    fn failed_units_parsing() {
        let out =
            "nginx.service loaded failed failed A web server\nfoo.timer loaded failed failed Foo\n";
        assert_eq!(parse_failed_units(out), ["nginx.service", "foo.timer"]);
        assert!(parse_failed_units("").is_empty());
    }

    #[test]
    fn time_machine_parsing() {
        let dt = parse_tm_backup("/Volumes/.timemachine/ABC/2026-12-10-101530.backup\n").unwrap();
        assert_eq!(dt.to_string(), "2026-12-10T10:15:30");
        assert!(parse_tm_backup("").is_none());
        assert!(parse_tm_backup("/Volumes/x/not-a-date").is_none());
    }

    #[test]
    fn arch_kernel_check() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("6.12.1-arch1-1")).unwrap();
        assert!(!kernel_replaced("6.12.1-arch1-1", dir.path()));
        assert!(kernel_replaced("6.11.9-arch1-1", dir.path()));
        assert!(!kernel_replaced(
            "6.11.9-arch1-1",
            &dir.path().join("missing")
        ));
    }

    #[test]
    fn package_list_summary() {
        assert_eq!(summarize_list(["a", "b"].into_iter()), "a, b");
        assert_eq!(
            summarize_list(["a", "b", "c", "d", "e"].into_iter()),
            "a, b, c, and 2 more"
        );
        assert_eq!(summarize_list(std::iter::empty()), "");
    }

    #[test]
    fn vhdx() {
        const G: u64 = 1_073_741_824;
        assert!(vhdx_finding(300 * G, 100 * G).is_warn());
        assert!(!vhdx_finding(110 * G, 100 * G).is_warn());
        assert!(!vhdx_finding(12 * G, 4 * G).is_warn()); // ratio high, but < 10 GiB to gain
    }

    #[test]
    fn docker_volume_counting() {
        let hex = "a".repeat(64);
        let out = format!(
            "{hex}\n{}\nvscode\npg_data\n\n",
            "0123456789abcdef".repeat(4)
        );
        assert_eq!(count_anonymous_volumes(&out), 2);
        assert_eq!(count_anonymous_volumes(""), 0);
        assert!(!docker_volume_finding(49, 50).is_warn());
        let w = docker_volume_finding(18_097, 50);
        assert!(w.is_warn() && w.message.starts_with("18097 unused"));
    }

    #[test]
    fn last_run() {
        let now = Timestamp::from_second(1_766_000_000).unwrap();
        let days_ago = |d: i64| Some(Timestamp::from_second(1_766_000_000 - d * 86_400).unwrap());
        assert!(!last_run_age(days_ago(3), 14, now).is_warn());
        assert!(last_run_age(days_ago(20), 14, now).is_warn());
        assert!(!last_run_age(None, 14, now).is_warn());
    }
}
