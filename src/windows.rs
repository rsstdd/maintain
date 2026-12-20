//! Windows health as seen from WSL: Defender, Windows Update, crashes and
//! disk errors in the event logs, drive health and space, Windows processes,
//! failed services, clutter, and battery wear.
//!
//! One PowerShell probe gathers everything as `key=value` lines. It runs as
//! the Windows user without admin rights and only reads.

use crate::health::{DiskUsage, Finding, disk_finding};
use crate::resources::parse_kv;
use crate::sys;

/// Virus definitions older than this many days are stale.
const SIGNATURE_MAX_DAYS: u64 = 3;
/// No quick scan for this many days is a warning.
const QUICK_SCAN_MAX_DAYS: u64 = 7;
/// Defender reports this for "never".
const NEVER: u64 = u32::MAX as u64;
/// Monthly patches, plus slack for a skipped week.
const UPDATE_MAX_DAYS: u64 = 40;
/// Shutting down with Fast Startup on doesn't restart Windows, so uptime keeps
/// growing until a real restart.
const UPTIME_MAX_DAYS: u64 = 14;
/// Hard resets happen (holding the power button); several in a week don't.
const POWER_LOSS_WARN: u64 = 2;
/// The same app crashing this often in a week is worth knowing about.
const APP_CRASH_WARN: u64 = 5;
/// Retried reads happen on flaky USB or expansion-card storage; many suggest a
/// failing drive or cable.
const DISK_RETRY_WARN: u64 = 10;
const HOG_MEM_FRACTION: f64 = 0.25;
/// Average share of one CPU core since the process started ...
const RUNAWAY_CORE_FRACTION: f64 = 0.8;
/// ... for at least this long.
const RUNAWAY_MIN_SECS: u64 = 3600;
/// Below this the battery noticeably shortens runtime.
const BATTERY_MIN_PERCENT: u64 = 70;
const RECYCLE_BIN_INFO_BYTES: u64 = 1 << 30;
/// Reported elsewhere (WSL memory) or part of Windows itself.
const NOT_APPS: &[&str] = &[
    "vmmemWSL",
    "vmmem",
    "Memory Compression",
    "System",
    "Registry",
];

/// Disk events at error or warning level from the System log, last 7 days:
/// 7 bad block, 51 paging error, 55 file system corruption, 98 volume needs
/// repair. 153 (IO retried) is counted separately.
const PROBE: &str = r#"
$ErrorActionPreference = 'SilentlyContinue'
$now = Get-Date
$d = Get-MpComputerStatus
if ($d) {
  "def_service=$($d.AMServiceEnabled)"; "def_rtp=$($d.RealTimeProtectionEnabled)"
  "def_tamper=$($d.IsTamperProtected)"; "def_sig_age=$($d.AntivirusSignatureAge)"
  "def_quick_age=$($d.QuickScanAge)"; "def_full_age=$($d.FullScanAge)"
  "def_recent=$((Get-MpThreatDetection | Where-Object InitialDetectionTime -gt $now.AddDays(-30) | Measure-Object).Count)"
  "def_active=$((Get-MpThreat | Where-Object IsActive | Measure-Object).Count)"
}
Get-CimInstance -Namespace root/SecurityCenter2 AntiVirusProduct | ForEach-Object { "av=$($_.displayName)" }
$cv = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion'
"reboot=$((Test-Path "$cv\WindowsUpdate\Auto Update\RebootRequired") -or (Test-Path "$cv\Component Based Servicing\RebootPending"))"
$s = (New-Object -ComObject Microsoft.Update.Session).CreateUpdateSearcher()
$n = $s.GetTotalHistoryCount()
if ($n) {
  $last = $s.QueryHistory(0, [Math]::Min($n, 200)) |
    Where-Object { $_.ResultCode -eq 2 -and $_.Title -notmatch 'Security Intelligence|Defender Antivirus' } |
    Sort-Object Date -Descending | Select-Object -First 1
  if ($last) { "update_days=$([int]($now.ToUniversalTime() - $last.Date).TotalDays)" }
}
$os = Get-CimInstance Win32_OperatingSystem
"uptime_days=$([int]($now - $os.LastBootUpTime).TotalDays)"
$since = $now.AddDays(-7)
"bsod=$((Get-WinEvent -FilterHashtable @{LogName='System'; ProviderName='Microsoft-Windows-WER-SystemErrorReporting'; Id=1001; StartTime=$since} | Measure-Object).Count)"
"power_loss=$((Get-WinEvent -FilterHashtable @{LogName='System'; ProviderName='Microsoft-Windows-Kernel-Power'; Id=41; StartTime=$since} | Measure-Object).Count)"
"disk_errors=$((Get-WinEvent -FilterHashtable @{LogName='System'; Id=7,51,55,98; Level=1,2,3; StartTime=$since} | Measure-Object).Count)"
"disk_retries=$((Get-WinEvent -FilterHashtable @{LogName='System'; Id=153; Level=1,2,3; StartTime=$since} | Measure-Object).Count)"
Get-WinEvent -FilterHashtable @{LogName='Application'; ProviderName='Application Error'; Id=1000; StartTime=$since} |
  ForEach-Object { $_.Properties[0].Value } | Group-Object | ForEach-Object { "crash=$($_.Name)|$($_.Count)" }
Get-CimInstance Win32_LogicalDisk -Filter 'DriveType=3' | ForEach-Object { "drive=$($_.DeviceID)|$($_.FreeSpace)|$($_.Size)" }
Get-PhysicalDisk | ForEach-Object { "physical=$($_.FriendlyName)|$($_.HealthStatus)|$($_.OperationalStatus)" }
"cores=$((Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors)"
"total_bytes=$($os.TotalVisibleMemorySize * 1KB)"
Get-Process | Where-Object { $_.WorkingSet64 -ge 500MB -or $_.CPU -ge 600 } | ForEach-Object {
  $age = if ($_.StartTime) { [int]($now - $_.StartTime).TotalSeconds } else { '' }
  "proc=$($_.ProcessName)|$($_.Id)|$($_.WorkingSet64)|$([int]$_.CPU)|$age"
}
Get-CimInstance Win32_Service -Filter "StartMode='Auto' AND State='Stopped'" |
  Where-Object { -not $_.DelayedAutoStart -and $_.ExitCode -ne 0 -and $_.ExitCode -ne 1077 } |
  ForEach-Object { "service=$($_.DisplayName)|$($_.ExitCode)" }
$bin = (New-Object -ComObject Shell.Application).NameSpace(10)
if ($bin) { "recycle_bytes=$(($bin.Items() | ForEach-Object { $_.ExtendedProperty('Size') } | Measure-Object -Sum).Sum)" }
"windows_old=$(Test-Path "$env:SystemDrive\Windows.old")"
$design = (Get-CimInstance -Namespace root/wmi BatteryStaticData | Select-Object -First 1).DesignedCapacity
$full = (Get-CimInstance -Namespace root/wmi BatteryFullChargedCapacity | Select-Object -First 1).FullChargedCapacity
if ($design -and $full) { "battery=$full|$design" }
"probe_complete=health"
"#;

pub fn run(disk_warn_percent: u8) -> Result<Vec<Finding>, String> {
    probe_findings(
        sys::probe(
            &sys::win(sys::POWERSHELL),
            &["-NoProfile", "-NonInteractive", "-Command", PROBE],
            "probe_complete=health",
        ),
        disk_warn_percent,
    )
}

fn probe_findings(
    result: Result<String, String>,
    disk_warn_percent: u8,
) -> Result<Vec<Finding>, String> {
    let out = result?;
    let kv = parse_kv(&out);
    let probe = Probe::new(&kv);
    if !has_required_data(&probe) {
        return Err("returned incomplete output (required Windows system data is missing)".into());
    }
    Ok(findings(&probe, disk_warn_percent))
}

fn has_required_data(probe: &Probe<'_>) -> bool {
    ["reboot", "windows_old"]
        .iter()
        .all(|key| probe.flag(key).is_some())
        && ["uptime_days", "cores", "total_bytes"]
            .iter()
            .all(|key| probe.num(key).is_some_and(|value| value > 0))
}

struct Probe<'a> {
    kv: &'a [(String, String)],
}

impl<'a> Probe<'a> {
    fn new(kv: &'a [(String, String)]) -> Self {
        Self { kv }
    }

    fn get(&self, k: &str) -> Option<&'a str> {
        self.kv
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.trim())
    }

    fn num(&self, k: &str) -> Option<u64> {
        self.get(k)?.parse().ok()
    }

    fn flag(&self, k: &str) -> Option<bool> {
        match self.get(k)? {
            "True" => Some(true),
            "False" => Some(false),
            _ => None,
        }
    }

    /// Every value of `k`.
    fn all(&self, k: &str) -> Vec<&'a str> {
        self.kv
            .iter()
            .filter(|(key, _)| key == k)
            .map(|(_, v)| v.trim())
            .collect()
    }

    /// Every `k=a|b|c` row, split on `|`.
    fn rows(&self, k: &str) -> Vec<Vec<&'a str>> {
        self.all(k)
            .into_iter()
            .map(|v| v.split('|').collect())
            .collect()
    }
}

fn findings(p: &Probe, disk_warn_percent: u8) -> Vec<Finding> {
    let mut out = Vec::new();
    out.extend(defender(p));
    out.extend(updates(p));
    out.extend(stability(p));
    out.extend(drives(p, disk_warn_percent));
    out.extend(processes(p));
    out.extend(services(p));
    out.extend(clutter(p));
    out.extend(battery(p));
    out
}

fn days(n: u64) -> String {
    if n == 1 {
        "1 day".into()
    } else {
        format!("{n} days")
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

fn defender(p: &Probe) -> Vec<Finding> {
    let others: Vec<&str> = p
        .all("av")
        .into_iter()
        .filter(|n| !n.eq_ignore_ascii_case("Windows Defender"))
        .collect();
    let Some(service) = p.flag("def_service") else {
        return Vec::new();
    };
    if !service {
        return vec![if others.is_empty() {
            Finding::warn(
                "defender",
                "Microsoft Defender isn't running and no other antivirus is registered",
            )
        } else {
            Finding::ok("defender", format!("protected by {}", others.join(", ")))
        }];
    }

    let mut problems = Vec::new();
    if p.flag("def_rtp") == Some(false) {
        problems.push("real-time protection is off".to_string());
    }
    if p.flag("def_tamper") == Some(false) {
        problems.push("tamper protection is off".to_string());
    }
    if let Some(age) = p.num("def_sig_age").filter(|a| *a > SIGNATURE_MAX_DAYS) {
        problems.push(format!(
            "virus definitions are {} old (`maintain --with defender-signatures`)",
            days(age)
        ));
    }
    let quick = p.num("def_quick_age");
    match quick {
        Some(NEVER) => problems.push("no quick scan has ever run".into()),
        Some(age) if age > QUICK_SCAN_MAX_DAYS => problems.push(format!(
            "last quick scan was {} ago (`maintain --with defender-scan`)",
            days(age)
        )),
        _ => {}
    }

    let mut out = Vec::new();
    out.push(if problems.is_empty() {
        let scan = |k: &str| match p.num(k) {
            Some(NEVER) | None => "never".to_string(),
            Some(0) => "today".to_string(),
            Some(a) => format!("{} ago", days(a)),
        };
        Finding::ok(
            "defender",
            format!(
                "real-time protection on; last quick scan {}, last full scan {}",
                scan("def_quick_age"),
                scan("def_full_age")
            ),
        )
    } else {
        Finding::warn("defender", problems.join("; "))
    });

    let active = p.num("def_active").unwrap_or(0);
    let recent = p.num("def_recent").unwrap_or(0);
    if active > 0 {
        out.push(Finding::warn(
            "defender threats",
            format!("{active} active threat(s); open Windows Security > Protection history"),
        ));
    } else if recent > 0 {
        out.push(Finding::warn(
            "defender threats",
            format!(
                "{recent} threat(s) detected in the last 30 days; check Windows Security > Protection history"
            ),
        ));
    }
    out
}

fn updates(p: &Probe) -> Vec<Finding> {
    let mut out = Vec::new();
    if p.flag("reboot") == Some(true) {
        out.push(Finding::warn(
            "windows update",
            "restart Windows to finish installing updates",
        ));
    } else if let Some(n) = p.num("update_days") {
        out.push(if n > UPDATE_MAX_DAYS {
            Finding::warn(
                "windows update",
                format!(
                    "no Windows update installed in {}; check Settings > Windows Update",
                    days(n)
                ),
            )
        } else {
            Finding::ok(
                "windows update",
                format!("last update installed {} ago", days(n)),
            )
        });
    }
    if let Some(n) = p.num("uptime_days").filter(|n| *n > UPTIME_MAX_DAYS) {
        out.push(Finding::warn(
            "windows uptime",
            format!(
                "Windows has been up {}; use Restart (Shut down doesn't fully restart with Fast Startup on)",
                days(n)
            ),
        ));
    }
    out
}

fn stability(p: &Probe) -> Vec<Finding> {
    let mut out = Vec::new();
    let bsod = p.num("bsod").unwrap_or(0);
    let power = p.num("power_loss").unwrap_or(0);
    let mut parts = Vec::new();
    if bsod > 0 {
        parts.push(format!("{bsod} blue screen(s)"));
    }
    if power > 0 {
        parts.push(format!("{power} unexpected shutdown(s)"));
    }
    if p.get("bsod").is_none() {
        // The event log wasn't read: claim nothing.
    } else if parts.is_empty() {
        out.push(Finding::ok(
            "windows crashes",
            "no crashes in the last 7 days",
        ));
    } else {
        let msg = format!("{} in the last 7 days", parts.join(" and "));
        out.push(if bsod > 0 || power >= POWER_LOSS_WARN {
            Finding::warn(
                "windows crashes",
                format!("{msg}; see Reliability Monitor (`perfmon /rel`)"),
            )
        } else {
            Finding::ok("windows crashes", msg)
        });
    }

    let mut crashing: Vec<(&str, u64)> = p
        .rows("crash")
        .into_iter()
        .filter_map(|r| Some((*r.first()?, r.get(1)?.parse().ok()?)))
        .filter(|(_, n)| *n >= APP_CRASH_WARN)
        .collect();
    crashing.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    if !crashing.is_empty() {
        let list: Vec<String> = crashing
            .iter()
            .map(|(app, n)| format!("{app} ({n}x)"))
            .collect();
        out.push(Finding::warn(
            "app crashes",
            format!("crashed repeatedly in the last 7 days: {}", list.join(", ")),
        ));
    }

    let errors = p.num("disk_errors").unwrap_or(0);
    let retries = p.num("disk_retries").unwrap_or(0);
    if errors > 0 {
        out.push(Finding::warn(
            "disk errors",
            format!(
                "{errors} disk or file system error(s) in the last 7 days; back up, then check the drive (Event Viewer > System)"
            ),
        ));
    } else if retries >= DISK_RETRY_WARN {
        out.push(Finding::warn(
            "disk errors",
            format!("{retries} retried disk reads in the last 7 days; a drive or its connection may be failing"),
        ));
    }
    out
}

fn drives(p: &Probe, warn_percent: u8) -> Vec<Finding> {
    let mut out = Vec::new();
    for r in p.rows("drive") {
        // C: is already checked through /mnt/c.
        let [letter, free, size] = r[..] else {
            continue;
        };
        if letter.eq_ignore_ascii_case("C:") {
            continue;
        }
        let (Ok(free), Ok(size)) = (free.parse::<u64>(), size.parse::<u64>()) else {
            continue;
        };
        if size == 0 {
            continue;
        }
        let used = size.saturating_sub(free);
        out.push(disk_finding(
            &DiskUsage {
                mount: letter.to_string(),
                percent: (used * 100).div_ceil(size) as u8,
                used_kb: used / 1024,
                avail_kb: free / 1024,
            },
            warn_percent,
        ));
    }

    let mut bad = Vec::new();
    let mut good = 0;
    for r in p.rows("physical") {
        let [name, health, status] = r[..] else {
            continue;
        };
        if health.eq_ignore_ascii_case("Healthy") {
            good += 1;
        } else {
            bad.push(format!("{name} ({health}, {status})"));
        }
    }
    if !bad.is_empty() {
        out.push(Finding::warn(
            "drive health",
            format!("drive reports a problem: {}; back it up", bad.join(", ")),
        ));
    } else if good > 0 {
        out.push(Finding::ok(
            "drive health",
            format!("{good} drive(s) report healthy"),
        ));
    }
    out
}

#[derive(Debug, PartialEq)]
struct WinProc<'a> {
    name: &'a str,
    pid: &'a str,
    bytes: u64,
    cpu_secs: u64,
    age_secs: Option<u64>,
}

fn processes(p: &Probe) -> Vec<Finding> {
    let procs: Vec<WinProc> = p
        .rows("proc")
        .into_iter()
        .filter_map(|r| {
            let [name, pid, bytes, cpu, age] = r[..] else {
                return None;
            };
            Some(WinProc {
                name,
                pid,
                bytes: bytes.parse().ok()?,
                cpu_secs: cpu.parse().unwrap_or(0),
                age_secs: age.parse().ok(),
            })
        })
        .filter(|w| !NOT_APPS.iter().any(|n| n.eq_ignore_ascii_case(w.name)))
        .collect();
    let total = p.num("total_bytes").unwrap_or(0);
    let mut out = Vec::new();

    for w in &procs {
        // Processes whose start time Windows hides from us are skipped.
        let runaway = w.age_secs.filter(|&a| {
            a >= RUNAWAY_MIN_SECS && w.cpu_secs as f64 >= a as f64 * RUNAWAY_CORE_FRACTION
        });
        if let Some(age) = runaway {
            out.push(Finding::warn(
                "windows processes",
                format!(
                    "{} (PID {}) has averaged {:.0}% of a CPU core for {:.1} h; close or restart it",
                    w.name,
                    w.pid,
                    w.cpu_secs as f64 * 100.0 / age as f64,
                    age as f64 / 3600.0
                ),
            ));
        }
        if total > 0 && w.bytes as f64 > total as f64 * HOG_MEM_FRACTION {
            out.push(Finding::warn(
                "windows processes",
                format!(
                    "{} (PID {}) is using {}, over a quarter of Windows memory",
                    w.name,
                    w.pid,
                    gib(w.bytes)
                ),
            ));
        }
    }
    if out.is_empty() {
        let mut by_mem: Vec<&WinProc> = procs.iter().filter(|w| w.bytes >= 500 << 20).collect();
        by_mem.sort_by_key(|w| std::cmp::Reverse(w.bytes));
        if !by_mem.is_empty() {
            let list: Vec<String> = by_mem
                .iter()
                .take(3)
                .map(|w| format!("{} {}", w.name, gib(w.bytes)))
                .collect();
            out.push(Finding::ok(
                "windows processes",
                format!("largest: {}", list.join(", ")),
            ));
        }
    }
    out
}

fn services(p: &Probe) -> Vec<Finding> {
    let failed: Vec<String> = p
        .rows("service")
        .into_iter()
        .filter_map(|r| Some(format!("{} (exit {})", r.first()?, r.get(1)?)))
        .collect();
    if failed.is_empty() {
        return Vec::new();
    }
    vec![Finding::warn(
        "windows services",
        format!(
            "automatic services stopped with an error: {}",
            failed.join(", ")
        ),
    )]
}

fn clutter(p: &Probe) -> Vec<Finding> {
    let mut parts = Vec::new();
    if let Some(b) = p
        .num("recycle_bytes")
        .filter(|b| *b >= RECYCLE_BIN_INFO_BYTES)
    {
        parts.push(format!("Recycle Bin holds {}", gib(b)));
    }
    if p.flag("windows_old") == Some(true) {
        parts.push(
            "Windows.old from the last upgrade is still there (Settings > System > Storage > Temporary files)"
                .to_string(),
        );
    }
    if parts.is_empty() {
        return Vec::new();
    }
    vec![Finding::ok("windows clutter", parts.join("; "))]
}

fn battery(p: &Probe) -> Option<Finding> {
    let r = p.rows("battery").into_iter().next()?;
    let (full, design): (u64, u64) = (r.first()?.parse().ok()?, r.get(1)?.parse().ok()?);
    if design == 0 {
        return None;
    }
    let pct = full * 100 / design;
    let msg = format!("battery holds {pct}% of its original capacity");
    Some(if pct < BATTERY_MIN_PERCENT {
        Finding::warn("battery", format!("{msg}; consider replacing it"))
    } else {
        Finding::ok("battery", msg)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_probe(text: &str) -> Vec<Finding> {
        findings(&Probe::new(&parse_kv(text)), 85)
    }

    fn find<'a>(fs: &'a [Finding], check: &str) -> Vec<&'a Finding> {
        fs.iter().filter(|f| f.check == check).collect()
    }

    /// Output captured from a healthy machine.
    const HEALTHY: &str = "\
def_service=True\r
def_rtp=True
def_tamper=True
def_sig_age=0
def_quick_age=2
def_full_age=4294967295
def_recent=0
def_active=0
av=Windows Defender
reboot=False
update_days=8
uptime_days=1
bsod=0
power_loss=1
disk_errors=0
disk_retries=2
crash=Discord.exe|7
crash=backgroundTaskHost.exe|4
drive=C:|1606314672128|2044971708416
drive=D:|684956057600|1000192081920
physical=FRMW 1TB Card|Healthy|OK
physical=WD PC SN8000S SDEPNRG-2T00|Healthy|OK
cores=24
total_bytes=51314536448
proc=chrome|27204|499134464|2495|91388
proc=claude|27496|653037568|402|19496
proc=Memory Compression|4900|2440388608|0|
proc=vmmemWSL|38332|14547881984|0|
recycle_bytes=9632650848
windows_old=False
";

    #[test]
    fn healthy_machine() {
        let fs = run_probe(HEALTHY);
        let warns: Vec<_> = fs.iter().filter(|f| f.is_warn()).collect();
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert_eq!(warns[0].check, "app crashes");
        assert!(warns[0].message.contains("Discord.exe (7x)"));
        assert!(!warns[0].message.contains("backgroundTaskHost"));

        let d = &find(&fs, "defender")[0];
        assert!(d.message.contains("quick scan 2 days ago"));
        assert!(d.message.contains("full scan never"));
        assert_eq!(
            find(&fs, "windows update")[0].message,
            "last update installed 8 days ago"
        );
        assert_eq!(
            find(&fs, "windows crashes")[0].message,
            "1 unexpected shutdown(s) in the last 7 days"
        );
        let disks = find(&fs, "disk");
        assert_eq!(disks.len(), 1, "C: is left to the /mnt/c check");
        assert!(disks[0].message.starts_with("D: is 32% full"));
        assert_eq!(
            find(&fs, "drive health")[0].message,
            "2 drive(s) report healthy"
        );
        // vmmemWSL and Memory Compression are not apps; chrome is under 500 MiB.
        assert_eq!(
            find(&fs, "windows processes")[0].message,
            "largest: claude 0.6 GiB"
        );
        assert_eq!(
            find(&fs, "windows clutter")[0].message,
            "Recycle Bin holds 9.0 GiB"
        );
        assert!(find(&fs, "disk errors").is_empty() && find(&fs, "battery").is_empty());
    }

    #[test]
    fn defender_problems() {
        let fs = run_probe(
            "def_service=True\ndef_rtp=False\ndef_tamper=False\ndef_sig_age=5\n\
             def_quick_age=4294967295\ndef_recent=2\ndef_active=0\n",
        );
        let d = &find(&fs, "defender")[0];
        assert!(d.is_warn());
        for part in [
            "real-time protection is off",
            "tamper protection is off",
            "5 days old",
            "no quick scan has ever run",
        ] {
            assert!(d.message.contains(part), "{part}: {}", d.message);
        }
        assert!(
            find(&fs, "defender threats")[0]
                .message
                .starts_with("2 threat(s) detected")
        );

        let fs = run_probe("def_service=True\ndef_quick_age=9\ndef_active=1\ndef_recent=1\n");
        assert!(find(&fs, "defender")[0].message.contains("9 days ago"));
        assert!(
            find(&fs, "defender threats")[0]
                .message
                .starts_with("1 active threat")
        );
    }

    #[test]
    fn defender_replaced_by_other_antivirus() {
        let fs = run_probe("def_service=False\nav=Windows Defender\nav=Norton 360\n");
        let d = &find(&fs, "defender")[0];
        assert!(!d.is_warn());
        assert_eq!(d.message, "protected by Norton 360");

        assert!(run_probe("def_service=False\nav=Windows Defender\n")[0].is_warn());
        // No Defender data at all (probe failed): say nothing.
        assert!(find(&run_probe("av=Norton 360\n"), "defender").is_empty());
    }

    #[test]
    fn updates_and_restarts() {
        let fs = run_probe("reboot=True\nupdate_days=50\nuptime_days=20\n");
        assert_eq!(
            find(&fs, "windows update")[0].message,
            "restart Windows to finish installing updates"
        );
        assert!(
            find(&fs, "windows uptime")[0]
                .message
                .contains("up 20 days")
        );

        let fs = run_probe("reboot=False\nupdate_days=50\nuptime_days=3\n");
        assert!(find(&fs, "windows update")[0].is_warn());
        assert!(find(&fs, "windows uptime").is_empty());
    }

    #[test]
    fn crashes_and_disk_errors() {
        let fs = run_probe("bsod=1\npower_loss=0\ndisk_errors=0\ndisk_retries=12\n");
        let c = &find(&fs, "windows crashes")[0];
        assert!(c.is_warn() && c.message.starts_with("1 blue screen(s) in"));
        assert!(
            find(&fs, "disk errors")[0]
                .message
                .starts_with("12 retried")
        );

        let fs = run_probe("bsod=0\npower_loss=3\ndisk_errors=1\ndisk_retries=50\n");
        assert!(find(&fs, "windows crashes")[0].is_warn());
        let d = find(&fs, "disk errors");
        assert_eq!(d.len(), 1);
        assert!(d[0].message.starts_with("1 disk or file system error"));

        let fs = run_probe("bsod=0\npower_loss=0\n");
        assert_eq!(
            find(&fs, "windows crashes")[0].message,
            "no crashes in the last 7 days"
        );
    }

    #[test]
    fn drives_and_health() {
        let fs = run_probe(
            "drive=D:|50|1000\ndrive=E:|0|0\nphysical=Old HDD|Warning|Degraded\nphysical=SSD|Healthy|OK\n",
        );
        let disks = find(&fs, "disk");
        assert_eq!(disks.len(), 1);
        assert!(disks[0].is_warn() && disks[0].message.starts_with("D: is 95% full"));
        let h = &find(&fs, "drive health")[0];
        assert!(h.is_warn() && h.message.contains("Old HDD (Warning, Degraded)"));
    }

    #[test]
    fn runaway_and_hungry_windows_processes() {
        let fs = run_probe(
            "total_bytes=16000000000\n\
             proc=spinner|1|100|7200|7200\n\
             proc=short|2|100|500|500\n\
             proc=hog|3|5000000000|10|99999\n\
             proc=system thing|4|100|99999|\n\
             proc=vmmem|5|9000000000|0|\n",
        );
        let w: Vec<&str> = find(&fs, "windows processes")
            .iter()
            .map(|f| f.message.as_str())
            .collect();
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].starts_with("spinner (PID 1) has averaged 100% of a CPU core for 2.0 h"));
        assert!(w[1].starts_with("hog (PID 3) is using 4.7 GiB"));
    }

    #[test]
    fn services_clutter_and_battery() {
        let fs = run_probe(
            "service=Print Spooler|1066\nwindows_old=True\nrecycle_bytes=100\nbattery=40000|60000\n",
        );
        assert_eq!(
            find(&fs, "windows services")[0].message,
            "automatic services stopped with an error: Print Spooler (exit 1066)"
        );
        let c = &find(&fs, "windows clutter")[0].message;
        assert!(c.starts_with("Windows.old") && !c.contains("Recycle"));
        let b = &find(&fs, "battery")[0];
        assert!(b.is_warn() && b.message.starts_with("battery holds 66%"));
        assert!(!run_probe("battery=55000|60000\n")[0].is_warn());
    }

    #[test]
    fn empty_probe_claims_nothing() {
        assert_eq!(run_probe(""), Vec::new());
    }

    #[test]
    fn probe_failure_is_returned_to_health_checks() {
        let error =
            probe_findings(Err("powershell.exe exited with code 1".into()), 85).unwrap_err();
        assert!(error.contains("exited with code 1"));
    }

    #[test]
    fn missing_required_probe_data_is_reported() {
        let output = "probe_complete=health\n".to_string();
        let error = probe_findings(Ok(output), 85).unwrap_err();
        assert!(error.contains("required Windows system data is missing"));
    }
}
