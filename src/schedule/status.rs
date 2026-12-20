//! `maintain schedule status`: asks the scheduler about the installed job,
//! compares it with what `schedule install` would set up now, and summarizes
//! the latest maintain run.
//!
//! Exit codes: 0 healthy; 1 missing, disabled, drifted or the latest run
//! failed; 2 (returned as `Err`) when a query can't be completed.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use super::{Backend, Frequency, LAUNCHD_LABEL, TASK_NAME, backend, plist_path, systemd_dir};
use crate::state::RunRecord;
use crate::sys;

/// What a scheduler reports about the installed job. `None` fields are ones
/// the scheduler doesn't provide or hasn't recorded yet.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub installed: bool,
    /// Problems the scheduler reports: not loaded, disabled, files missing.
    pub issues: Vec<String>,
    pub state: String,
    pub next: Option<String>,
    pub last_attempt: Option<String>,
    pub last_result: Option<String>,
    pub exe: Option<String>,
    /// `None` when this scheduler doesn't store a PATH for the job.
    pub path: Option<String>,
    pub frequency: Option<Frequency>,
    /// Where the job's output goes, when the job definition says.
    pub log: Option<String>,
}

/// How `schedule install` would set the job up right now.
pub(super) struct Current {
    pub exe: String,
    pub path: String,
    /// Only set when the config names a frequency, so an intentional
    /// `--every` override isn't reported as drift.
    pub frequency: Option<Frequency>,
}

// ---------------------------------------------------------------- queries

fn read_optional(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn query(program: &str, args: &[&str]) -> Result<Output, String> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run {program}: {e}"))
}

fn query_failed(program: &str, args: &[&str], out: &Output) -> String {
    let detail = String::from_utf8_lossy(&out.stderr);
    let detail = detail.trim();
    let mut msg = format!("`{program} {}` failed ({})", args.join(" "), out.status);
    if !detail.is_empty() {
        msg.push_str(": ");
        msg.push_str(&sys::sanitize(detail));
    }
    msg
}

fn systemctl_show(unit: &str, props: &[&str]) -> Result<String, String> {
    let mut args = vec!["--user", "show", unit, "--no-pager"];
    for p in props {
        args.extend(["-p", p]);
    }
    let out = query("systemctl", &args)?;
    if !out.status.success() {
        return Err(query_failed("systemctl", &args, &out));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn query_systemd() -> Result<Snapshot, String> {
    let dir = systemd_dir()?;
    let service = read_optional(&dir.join("maintain.service"))?;
    let timer = read_optional(&dir.join("maintain.timer"))?;
    if service.is_none() && timer.is_none() {
        return Ok(Snapshot::default());
    }
    let timer_show = systemctl_show(
        "maintain.timer",
        &[
            "LoadState",
            "ActiveState",
            "UnitFileState",
            "NextElapseUSecRealtime",
            "LastTriggerUSec",
        ],
    )?;
    let service_show = systemctl_show(
        "maintain.service",
        &["Result", "ExecMainStatus", "ExecMainExitTimestamp"],
    )?;
    Ok(parse_systemd(
        service.as_deref(),
        timer.as_deref(),
        &timer_show,
        &service_show,
    ))
}

/// launchctl's exit code for "Could not find service".
const LAUNCHCTL_NOT_FOUND: i32 = 113;

fn query_launchd() -> Result<Snapshot, String> {
    let Some(plist) = read_optional(&plist_path()?)? else {
        return Ok(Snapshot::default());
    };
    let uid = sys::uid().ok_or("could not read uid")?;
    let target = format!("gui/{uid}/{LAUNCHD_LABEL}");
    let args = ["print", target.as_str()];
    let out = query("launchctl", &args)?;
    let print = if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else if out.status.code() == Some(LAUNCHCTL_NOT_FOUND) {
        None
    } else {
        return Err(query_failed("launchctl", &args, &out));
    };
    let domain = format!("gui/{uid}");
    let args = ["print-disabled", domain.as_str()];
    let out = query("launchctl", &args)?;
    if !out.status.success() {
        return Err(query_failed("launchctl", &args, &out));
    }
    Ok(parse_launchd(
        &plist,
        print.as_deref(),
        &String::from_utf8_lossy(&out.stdout),
    ))
}

/// Reads the task through the ScheduledTasks module. "Not found" is told
/// apart from other failures by its error id, which doesn't depend on the
/// Windows display language (schtasks' text output does).
const TASK_PROBE: &str = r#"$ErrorActionPreference = 'Stop'
try { $t = Get-ScheduledTask -TaskPath '\' -TaskName 'TASK_NAME' }
catch {
  if ($_.FullyQualifiedErrorId -like 'CmdletizationQuery_NotFound*') { 'found=False'; 'probe_complete=schedule'; exit 0 }
  throw
}
$i = $t | Get-ScheduledTaskInfo
$x = [xml](Export-ScheduledTask -InputObject $t)
$cal = $x.Task.Triggers.CalendarTrigger
'found=True'
"state=$($t.State)"
"arguments=$($t.Actions[0].Arguments)"
if ($i.NextRunTime) { "next=$($i.NextRunTime.ToString('yyyy-MM-dd HH:mm'))" }
if ($i.LastRunTime -and $i.LastRunTime.Year -gt 2000) { "last=$($i.LastRunTime.ToString('yyyy-MM-dd HH:mm'))" }
"result=$($i.LastTaskResult)"
if ($cal.ScheduleByMonth) { 'schedule=monthly' } elseif ($cal.ScheduleByWeek) { 'schedule=weekly' } elseif ($cal.ScheduleByDay) { 'schedule=daily' }
'probe_complete=schedule'
"#;

fn query_task() -> Result<Snapshot, String> {
    let script = TASK_PROBE.replace("TASK_NAME", TASK_NAME);
    let out = sys::probe(
        &sys::win(sys::POWERSHELL),
        &["-NoProfile", "-NonInteractive", "-Command", &script],
        "probe_complete=schedule",
    )
    .map_err(|e| format!("Task Scheduler query failed: {e}"))?;
    parse_task(&out)
}

// ---------------------------------------------------------------- parsing

fn fields(show: &str) -> HashMap<&str, &str> {
    show.lines()
        .filter_map(|l| l.trim_end_matches('\r').split_once('='))
        .collect()
}

/// A value the scheduler actually recorded: not empty and not "n/a".
fn known(v: Option<&str>) -> Option<String> {
    v.map(str::trim)
        .filter(|v| !v.is_empty() && *v != "n/a")
        .map(String::from)
}

fn or_unknown(v: &str) -> &str {
    if v.is_empty() { "unknown" } else { v }
}

/// Undoes `systemd_quote`.
fn systemd_unquote(s: &str) -> String {
    let s = s.trim();
    let inner = s
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(s);
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next()),
            '%' => {
                out.push('%');
                if chars.clone().next() == Some('%') {
                    chars.next();
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn calendar_frequency(cal: &str) -> Option<Frequency> {
    match cal.trim() {
        "*-*-* 10:00:00" => Some(Frequency::Daily),
        "Sun *-*-* 10:00:00" => Some(Frequency::Weekly),
        "*-*-01 10:00:00" => Some(Frequency::Monthly),
        _ => None,
    }
}

pub(super) fn parse_systemd(
    service: Option<&str>,
    timer: Option<&str>,
    timer_show: &str,
    service_show: &str,
) -> Snapshot {
    let t = fields(timer_show);
    let s = fields(service_show);
    let get = |m: &HashMap<&str, &str>, k: &str| m.get(k).copied().unwrap_or("").trim().to_string();
    let (load, active, file) = (
        get(&t, "LoadState"),
        get(&t, "ActiveState"),
        get(&t, "UnitFileState"),
    );

    let mut issues = Vec::new();
    if service.is_none() {
        issues.push("maintain.service is missing".to_string());
    }
    if timer.is_none() {
        issues.push("maintain.timer is missing".to_string());
    }
    if load != "loaded" {
        issues.push(format!(
            "systemd hasn't loaded the timer (load state: {}); run `systemctl --user daemon-reload`",
            or_unknown(&load)
        ));
    } else {
        if active != "active" {
            issues.push(format!("the timer is {}, not active", or_unknown(&active)));
        }
        if !file.starts_with("enabled") {
            issues.push(format!(
                "the timer isn't enabled (unit file state: {})",
                or_unknown(&file)
            ));
        }
    }

    let last_result =
        known(s.get("ExecMainExitTimestamp").copied()).map(|_| match get(&s, "Result").as_str() {
            "success" => "succeeded".to_string(),
            r => format!(
                "failed: {}, exit status {}",
                or_unknown(r),
                or_unknown(&get(&s, "ExecMainStatus"))
            ),
        });

    let service = service.unwrap_or("");
    let exe = service
        .lines()
        .find_map(|l| l.strip_prefix("ExecStart="))
        .map(|v| systemd_unquote(v.trim().strip_suffix("--unattended").unwrap_or(v)));
    let path = service.lines().find_map(|l| {
        let v = systemd_unquote(l.strip_prefix("Environment=")?);
        v.strip_prefix("PATH=").map(String::from)
    });
    let frequency = timer
        .unwrap_or("")
        .lines()
        .find_map(|l| l.strip_prefix("OnCalendar="))
        .and_then(calendar_frequency);

    Snapshot {
        installed: true,
        issues,
        state: format!("timer {} ({})", or_unknown(&active), or_unknown(&file)),
        next: known(t.get("NextElapseUSecRealtime").copied()),
        last_attempt: known(t.get("LastTriggerUSec").copied()),
        last_result,
        exe,
        path,
        frequency,
        log: None,
    }
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The text of the first `<string>` after `<key>{key}</key>`.
fn plist_string(plist: &str, key: &str) -> Option<String> {
    let rest = plist.split(&format!("<key>{key}</key>")).nth(1)?;
    let rest = rest.split_once("<string>")?.1;
    Some(xml_unescape(rest.split_once("</string>")?.0))
}

pub(super) fn parse_launchd(plist: &str, print: Option<&str>, disabled: &str) -> Snapshot {
    let value = |key: &str| {
        print?.lines().find_map(|l| {
            l.trim()
                .strip_prefix(&format!("{key} = "))
                .map(str::to_string)
        })
    };
    let mut issues = Vec::new();
    if print.is_none() {
        issues.push(
            "launchd hasn't loaded the agent; run `maintain schedule install` to load it"
                .to_string(),
        );
    }
    let label = format!("\"{LAUNCHD_LABEL}\"");
    let is_disabled = disabled.lines().any(|l| {
        let l = l.trim();
        l.starts_with(&label) && (l.ends_with("=> disabled") || l.ends_with("=> true"))
    });
    if is_disabled {
        issues.push("launchd has the agent disabled".to_string());
    }

    let cal = plist
        .split("<key>StartCalendarInterval</key>")
        .nth(1)
        .and_then(|s| s.split("</dict>").next());
    let frequency = cal.map(|cal| {
        if cal.contains("<key>Day</key>") {
            Frequency::Monthly
        } else if cal.contains("<key>Weekday</key>") {
            Frequency::Weekly
        } else {
            Frequency::Daily
        }
    });
    let runs = value("runs");
    let last_result = value("last exit code")
        .and_then(|v| v.parse::<i64>().ok())
        .map(|code| {
            let outcome = if code == 0 {
                "succeeded".to_string()
            } else {
                format!("failed: exit {code}")
            };
            match &runs {
                Some(n) => format!("{outcome} ({n} runs since loaded)"),
                None => outcome,
            }
        });

    Snapshot {
        installed: true,
        issues,
        state: match (print.is_some(), is_disabled) {
            (false, _) => "not loaded".to_string(),
            (true, true) => "loaded, disabled".to_string(),
            (true, false) => format!(
                "loaded ({})",
                value("state").unwrap_or_else(|| "state unknown".into())
            ),
        },
        next: None,
        last_attempt: None,
        last_result,
        exe: plist_string(plist, "ProgramArguments"),
        path: plist_string(plist, "PATH"),
        frequency,
        log: plist_string(plist, "StandardOutPath"),
    }
}

/// Task Scheduler's result for a task that hasn't run yet (`SCHED_S_TASK_HAS_NOT_RUN`).
const TASK_HAS_NOT_RUN: u32 = 0x0004_1303;
/// Task Scheduler's result while the task is running (`SCHED_S_TASK_RUNNING`).
const TASK_RUNNING: u32 = 0x0004_1301;

pub(super) fn parse_task(out: &str) -> Result<Snapshot, String> {
    let kv = fields(out);
    let get = |k: &str| known(kv.get(k).copied());
    match get("found").as_deref() {
        Some("False") => return Ok(Snapshot::default()),
        Some("True") => {}
        _ => return Err("Task Scheduler query returned unexpected output".into()),
    }
    let state = get("state").unwrap_or_default();
    let mut issues = Vec::new();
    match state.as_str() {
        "Ready" | "Running" | "Queued" => {}
        "Disabled" => issues.push("Task Scheduler has the task disabled".to_string()),
        s => issues.push(format!("the task's state is {}", or_unknown(s))),
    }
    // The action is `wsl.exe -d "<distro>" -- "<exe>" --unattended`.
    let exe = get("arguments").and_then(|a| {
        let (_, cmd) = a.split_once(" -- ")?;
        let cmd = cmd.trim();
        let cmd = cmd.strip_suffix("--unattended").unwrap_or(cmd).trim();
        Some(cmd.trim_matches('"').to_string())
    });
    let last_result = match get("result").map(|r| r.parse::<i64>()) {
        None => None,
        Some(Err(_)) => return Err("Task Scheduler query returned an unreadable result".into()),
        Some(Ok(code)) => {
            // Results are HRESULTs; PowerShell may print them signed.
            let code = code as u32;
            match code {
                TASK_HAS_NOT_RUN => None,
                TASK_RUNNING => Some("running now".to_string()),
                0 => Some("succeeded".to_string()),
                c => Some(format!("failed: result 0x{c:X}")),
            }
        }
    };
    let frequency = match get("schedule").as_deref() {
        Some("daily") => Some(Frequency::Daily),
        Some("weekly") => Some(Frequency::Weekly),
        Some("monthly") => Some(Frequency::Monthly),
        _ => None,
    };
    Ok(Snapshot {
        installed: true,
        issues,
        state: or_unknown(&state).to_string(),
        next: get("next"),
        last_attempt: get("last"),
        last_result,
        exe,
        path: None,
        frequency,
        log: None,
    })
}

// ---------------------------------------------------------------- judging

fn run_failed(r: &RunRecord) -> bool {
    r.exit_code != 0 || r.failed_tasks() > 0
}

/// The entries only in one of two `PATH`s, for a short drift message.
fn path_diff(installed: &str, current: &str) -> String {
    let list = |entries: Vec<&str>| {
        let more = entries.len().saturating_sub(3);
        let mut s = entries.into_iter().take(3).collect::<Vec<_>>().join(", ");
        if more > 0 {
            s.push_str(&format!(" and {more} more"));
        }
        s
    };
    let a: Vec<&str> = installed.split(':').filter(|e| !e.is_empty()).collect();
    let b: Vec<&str> = current.split(':').filter(|e| !e.is_empty()).collect();
    let only_schedule: Vec<&str> = a.iter().copied().filter(|e| !b.contains(e)).collect();
    let only_yours: Vec<&str> = b.iter().copied().filter(|e| !a.contains(e)).collect();
    let mut parts = Vec::new();
    if !only_schedule.is_empty() {
        parts.push(format!("only in the schedule: {}", list(only_schedule)));
    }
    if !only_yours.is_empty() {
        parts.push(format!("only in yours: {}", list(only_yours)));
    }
    if parts.is_empty() {
        "same folders in a different order".into()
    } else {
        parts.join("; ")
    }
}

/// Everything that makes the schedule unhealthy. Empty means healthy.
pub(super) fn problems(snap: &Snapshot, cur: &Current, latest: Option<&RunRecord>) -> Vec<String> {
    if !snap.installed {
        return vec!["no schedule is installed; run `maintain schedule install`".into()];
    }
    let mut out = snap.issues.clone();
    match &snap.exe {
        None => out.push("can't read which executable the schedule runs".into()),
        Some(exe) if *exe != cur.exe => out.push(format!(
            "drift: the schedule runs {exe}, but this is {}",
            cur.exe
        )),
        Some(_) => {}
    }
    if let Some(path) = snap.path.as_ref().filter(|p| **p != cur.path) {
        out.push(format!(
            "drift: the schedule's PATH differs from yours ({})",
            path_diff(path, &cur.path)
        ));
    }
    if let Some(want) = cur.frequency {
        match snap.frequency {
            Some(got) if got == want => {}
            Some(got) => out.push(format!(
                "drift: the schedule runs {}, but the config sets {}",
                got.name(),
                want.name()
            )),
            None => out.push(format!(
                "drift: the schedule's timing isn't one maintain installs, and the config sets {}",
                want.name()
            )),
        }
    }
    if latest.is_some_and(run_failed) {
        out.push("the latest maintain run failed".into());
    }
    out
}

pub(super) fn exit_code(problems: &[String]) -> u8 {
    u8::from(!problems.is_empty())
}

/// A one-line summary of a run, then one line per warning it found.
pub(super) fn latest_run_lines(r: &RunRecord) -> Vec<String> {
    let kind = if r.dry_run {
        "dry run"
    } else if r.unattended {
        "unattended"
    } else {
        "started by hand"
    };
    let outcome = if run_failed(r) {
        format!("failed (exit {})", r.exit_code)
    } else {
        "succeeded".into()
    };
    let mut first = format!(
        "{} ({kind}): {outcome}; {} of {} tasks ok",
        crate::run::local(r.started),
        r.ok_tasks(),
        r.tasks.len()
    );
    let failed: Vec<&str> = r
        .tasks
        .iter()
        .filter(|t| t.is_problem())
        .map(|t| t.name.as_str())
        .collect();
    if !failed.is_empty() {
        first.push_str(&format!("; failed: {}", failed.join(", ")));
    }
    let warnings = r.warnings();
    first.push_str(&format!(
        "; {warnings} warning{}",
        if warnings == 1 { "" } else { "s" }
    ));
    let mut lines = vec![first];
    lines.extend(
        r.findings
            .iter()
            .filter(|f| f.is_warn())
            .map(|f| format!("warning: {}: {}", f.check, f.message)),
    );
    lines
}

// ---------------------------------------------------------------- output

fn backend_name(b: Backend) -> &'static str {
    match b {
        Backend::Systemd => "systemd user timer (maintain.timer)",
        Backend::Launchd => "launchd agent (com.github.rsstdd.maintain)",
        Backend::TaskScheduler => "Windows Task Scheduler (task \"maintain\")",
    }
}

fn log_pointer(b: Backend, snap: &Snapshot) -> String {
    match b {
        Backend::Systemd => "journalctl --user -u maintain.service".into(),
        Backend::Launchd => snap
            .log
            .clone()
            .unwrap_or_else(|| "unavailable (the agent sets no log file)".into()),
        Backend::TaskScheduler => {
            "Task Scheduler's History tab for \"maintain\" (taskschd.msc)".into()
        }
    }
}

fn current(ctx: &crate::run::Context) -> Result<Current, String> {
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| format!("can't find this executable: {e}"))?;
    Ok(Current {
        exe: exe.to_string_lossy().into_owned(),
        path: ctx.schedule_path().to_string_lossy().into_owned(),
        frequency: ctx.config.schedule.frequency,
    })
}

pub fn status(ctx: &crate::run::Context) -> Result<u8, String> {
    let Some(b) = backend(&ctx.platform) else {
        println!("Scheduler:    none supported on this system");
        println!("Status:       not scheduled");
        return Ok(1);
    };
    let cur = current(ctx)?;
    let snap = match b {
        Backend::Systemd => query_systemd(),
        Backend::Launchd => query_launchd(),
        Backend::TaskScheduler => query_task(),
    }?;
    let dir = crate::state::state_dir().ok_or("can't find the state directory (HOME not set)")?;
    let latest = crate::state::recent(&dir, 1)?.into_iter().next();

    // An empty label continues the field above.
    let field = |label: &str, value: &str| {
        let label = if label.is_empty() {
            String::new()
        } else {
            format!("{label}:")
        };
        println!("{label:<13} {}", sys::sanitize(value));
    };
    field("Scheduler", backend_name(b));
    if snap.installed {
        let launchd = b == Backend::Launchd;
        let not_reported = "unavailable (launchd doesn't report it)";
        field("State", &snap.state);
        field(
            "Next run",
            snap.next
                .as_deref()
                .unwrap_or(if launchd { not_reported } else { "unavailable" }),
        );
        field(
            "Last attempt",
            snap.last_attempt.as_deref().unwrap_or(if launchd {
                not_reported
            } else {
                "none recorded"
            }),
        );
        field(
            "Last result",
            snap.last_result.as_deref().unwrap_or("none recorded"),
        );
        field("Executable", snap.exe.as_deref().unwrap_or("unavailable"));
        field(
            "PATH",
            match &snap.path {
                Some(p) if *p == cur.path => "same as yours",
                Some(_) => "differs from yours",
                None if b == Backend::TaskScheduler => "not stored by Task Scheduler",
                None => "unavailable",
            },
        );
        let installed = snap
            .frequency
            .map_or("not one maintain installs", Frequency::name);
        field(
            "Frequency",
            &match cur.frequency {
                Some(f) => format!("{installed} (config sets {})", f.name()),
                None => format!("{installed} (config doesn't set one)"),
            },
        );
    } else {
        field("State", "not installed");
    }
    match &latest {
        Some(r) => {
            let mut lines = latest_run_lines(r).into_iter();
            field("Latest run", &lines.next().unwrap_or_default());
            for l in lines {
                field("", &l);
            }
        }
        None => field("Latest run", "no run recorded yet"),
    }
    if snap.installed {
        field("Logs", &log_pointer(b, &snap));
    }
    field("Run details", "maintain last, maintain history");

    let problems = problems(&snap, &cur, latest.as_ref());
    if problems.is_empty() {
        field("Status", "healthy");
    } else {
        field("Status", "needs attention");
        for p in &problems {
            field("", &format!("- {p}"));
        }
        if problems.iter().any(|p| p.starts_with("drift:")) {
            field(
                "",
                "Run `maintain schedule install` to update the schedule.",
            );
        }
    }
    Ok(exit_code(&problems))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::{Finding, Level};
    use crate::managers::Group;
    use crate::runner::Report;
    use jiff::Timestamp;

    const SERVICE: &str = "[Service]\nType=oneshot\nEnvironment=\"PATH=/usr/bin:/odd%%dir\"\nExecStart=\"/home/u/.cargo/bin/maintain\" --unattended\n";
    const TIMER: &str = "[Timer]\nOnCalendar=Sun *-*-* 10:00:00\nPersistent=true\n";
    const TIMER_OK: &str = "NextElapseUSecRealtime=Sun 2026-12-27 10:41:04 CET\nLastTriggerUSec=Sun 2026-12-20 10:34:01 CET\nLoadState=loaded\nActiveState=active\nUnitFileState=enabled\n";
    const SERVICE_OK: &str =
        "Result=success\nExecMainExitTimestamp=Sun 2026-12-20 10:35:45 CET\nExecMainStatus=0\n";

    fn current() -> Current {
        Current {
            exe: "/home/u/.cargo/bin/maintain".into(),
            path: "/usr/bin:/odd%dir".into(),
            frequency: None,
        }
    }

    fn record(exit_code: u8, tasks: Vec<Report>, findings: Vec<Finding>) -> RunRecord {
        RunRecord {
            started: Timestamp::from_second(1_800_000_000).unwrap(),
            finished: Timestamp::from_second(1_800_000_090).unwrap(),
            platform: "Linux (ubuntu)".into(),
            unattended: true,
            dry_run: false,
            tasks,
            findings,
            exit_code,
            log: None,
        }
    }

    fn ok_task(name: &str) -> Report {
        Report {
            name: name.into(),
            group: Group::Updates,
            steps: Vec::new(),
            skipped: None,
            deferred: false,
            changes: None,
        }
    }

    // ------------------------------------------------------------ systemd

    #[test]
    fn systemd_healthy() {
        let s = parse_systemd(Some(SERVICE), Some(TIMER), TIMER_OK, SERVICE_OK);
        assert!(s.installed);
        assert!(s.issues.is_empty(), "{:?}", s.issues);
        assert_eq!(s.state, "timer active (enabled)");
        assert_eq!(s.next.as_deref(), Some("Sun 2026-12-27 10:41:04 CET"));
        assert_eq!(
            s.last_attempt.as_deref(),
            Some("Sun 2026-12-20 10:34:01 CET")
        );
        assert_eq!(s.last_result.as_deref(), Some("succeeded"));
        assert_eq!(s.exe.as_deref(), Some("/home/u/.cargo/bin/maintain"));
        assert_eq!(s.path.as_deref(), Some("/usr/bin:/odd%dir"));
        assert_eq!(s.frequency, Some(Frequency::Weekly));
        assert!(problems(&s, &current(), None).is_empty());
    }

    #[test]
    fn systemd_round_trips_what_install_writes() {
        let exe = Path::new("/home/u/my \"bin\"/maintain");
        let path = "/usr/bin:/mnt/c/Program Files/x:/a%b\\c";
        let service = super::super::systemd_service(exe, path);
        let timer = super::super::systemd_timer(Frequency::Monthly);
        let s = parse_systemd(Some(&service), Some(&timer), TIMER_OK, SERVICE_OK);
        assert_eq!(s.exe.as_deref(), Some("/home/u/my \"bin\"/maintain"));
        assert_eq!(s.path.as_deref(), Some(path));
        assert_eq!(s.frequency, Some(Frequency::Monthly));
    }

    #[test]
    fn systemd_disabled_and_failed() {
        let show = "LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled\nNextElapseUSecRealtime=\nLastTriggerUSec=n/a\n";
        let failed = "Result=exit-code\nExecMainExitTimestamp=Sun 2026-12-20 10:35:45 CET\nExecMainStatus=1\n";
        let s = parse_systemd(Some(SERVICE), Some(TIMER), show, failed);
        assert_eq!(s.issues.len(), 2, "{:?}", s.issues);
        assert!(s.issues[0].contains("inactive"));
        assert!(s.issues[1].contains("disabled"));
        assert_eq!(s.next, None);
        assert_eq!(s.last_attempt, None);
        assert_eq!(
            s.last_result.as_deref(),
            Some("failed: exit-code, exit status 1")
        );
        assert_eq!(exit_code(&problems(&s, &current(), None)), 1);
    }

    #[test]
    fn systemd_never_ran_and_not_loaded() {
        let never = "Result=success\nExecMainExitTimestamp=\nExecMainStatus=0\n";
        let s = parse_systemd(Some(SERVICE), Some(TIMER), TIMER_OK, never);
        assert_eq!(s.last_result, None);

        let s = parse_systemd(
            None,
            Some(TIMER),
            "LoadState=not-found\nActiveState=inactive\n",
            never,
        );
        assert!(s.installed);
        assert!(
            s.issues
                .iter()
                .any(|i| i.contains("maintain.service is missing"))
        );
        assert!(s.issues.iter().any(|i| i.contains("daemon-reload")));
        assert_eq!(s.exe, None);
        assert!(
            problems(&s, &current(), None)
                .iter()
                .any(|p| p.contains("can't read"))
        );
    }

    // ------------------------------------------------------------ launchd

    fn plist(freq: Frequency) -> String {
        super::super::launchd_plist(
            Path::new("/opt/homebrew/bin/maintain"),
            "/opt/homebrew/bin:/usr/bin",
            Path::new("/Users/u/.local/state/maintain/scheduled.log"),
            freq,
        )
    }

    const PRINT: &str = "gui/501/com.github.rsstdd.maintain = {\n\tactive count = 0\n\tpath = /Users/u/Library/LaunchAgents/com.github.rsstdd.maintain.plist\n\ttype = LaunchAgent\n\tstate = not running\n\n\tprogram = /opt/homebrew/bin/maintain\n\truns = 3\n\tlast exit code = 0\n}\n";
    const ENABLED: &str = "disabled services = {\n\t\"com.apple.Siri.agent\" => disabled\n}\n";

    #[test]
    fn launchd_healthy() {
        let s = parse_launchd(&plist(Frequency::Weekly), Some(PRINT), ENABLED);
        assert!(s.installed && s.issues.is_empty(), "{:?}", s.issues);
        assert_eq!(s.state, "loaded (not running)");
        assert_eq!(s.next, None);
        assert_eq!(s.last_attempt, None);
        assert_eq!(
            s.last_result.as_deref(),
            Some("succeeded (3 runs since loaded)")
        );
        assert_eq!(s.exe.as_deref(), Some("/opt/homebrew/bin/maintain"));
        assert_eq!(s.path.as_deref(), Some("/opt/homebrew/bin:/usr/bin"));
        assert_eq!(s.frequency, Some(Frequency::Weekly));
        assert_eq!(
            s.log.as_deref(),
            Some("/Users/u/.local/state/maintain/scheduled.log")
        );
        assert_eq!(
            parse_launchd(&plist(Frequency::Daily), Some(PRINT), ENABLED).frequency,
            Some(Frequency::Daily)
        );
        assert_eq!(
            parse_launchd(&plist(Frequency::Monthly), Some(PRINT), ENABLED).frequency,
            Some(Frequency::Monthly)
        );
    }

    #[test]
    fn launchd_disabled_failed_and_unloaded() {
        let disabled = "disabled services = {\n\t\"com.github.rsstdd.maintain\" => disabled\n}\n";
        let failed = PRINT.replace("last exit code = 0", "last exit code = 1");
        let s = parse_launchd(&plist(Frequency::Weekly), Some(&failed), disabled);
        assert_eq!(s.issues, vec!["launchd has the agent disabled"]);
        assert_eq!(s.state, "loaded, disabled");
        assert_eq!(
            s.last_result.as_deref(),
            Some("failed: exit 1 (3 runs since loaded)")
        );

        let never = PRINT.replace("last exit code = 0", "last exit code = (never exited)");
        assert_eq!(
            parse_launchd(&plist(Frequency::Weekly), Some(&never), ENABLED).last_result,
            None
        );

        let s = parse_launchd(&plist(Frequency::Weekly), None, ENABLED);
        assert!(s.issues[0].contains("hasn't loaded"));
        assert_eq!(s.state, "not loaded");
        assert_eq!(exit_code(&problems(&s, &current(), None)), 1);
    }

    // ------------------------------------------------------------ Task Scheduler

    const TASK_OK: &str = "found=True\r\nstate=Ready\r\narguments=-d \"Ubuntu\" -- \"/home/u/.cargo/bin/maintain\" --unattended\r\nnext=2026-12-27 10:00\r\nlast=2026-12-20 10:00\r\nresult=0\r\nschedule=weekly\r\nprobe_complete=schedule\r\n";

    #[test]
    fn task_healthy() {
        let s = parse_task(TASK_OK).unwrap();
        assert!(s.installed && s.issues.is_empty());
        assert_eq!(s.exe.as_deref(), Some("/home/u/.cargo/bin/maintain"));
        assert_eq!(s.path, None);
        assert_eq!(s.next.as_deref(), Some("2026-12-27 10:00"));
        assert_eq!(s.last_attempt.as_deref(), Some("2026-12-20 10:00"));
        assert_eq!(s.last_result.as_deref(), Some("succeeded"));
        assert_eq!(s.frequency, Some(Frequency::Weekly));
        assert!(problems(&s, &current(), None).is_empty());
    }

    #[test]
    fn task_missing_disabled_failed_and_never_run() {
        let missing = parse_task("found=False\nprobe_complete=schedule\n").unwrap();
        assert!(!missing.installed);
        assert_eq!(exit_code(&problems(&missing, &current(), None)), 1);

        let s = parse_task(&TASK_OK.replace("state=Ready", "state=Disabled")).unwrap();
        assert_eq!(s.issues, vec!["Task Scheduler has the task disabled"]);

        let s = parse_task(&TASK_OK.replace("result=0", "result=2147942402")).unwrap();
        assert_eq!(s.last_result.as_deref(), Some("failed: result 0x80070002"));
        let s = parse_task(&TASK_OK.replace("result=0", "result=-2147024894")).unwrap();
        assert_eq!(s.last_result.as_deref(), Some("failed: result 0x80070002"));

        let never = TASK_OK
            .replace("result=0", "result=267011")
            .replace("last=2026-12-20 10:00\r\n", "");
        let s = parse_task(&never).unwrap();
        assert_eq!(s.last_result, None);
        assert_eq!(s.last_attempt, None);
        let s = parse_task(&TASK_OK.replace("result=0", "result=267009")).unwrap();
        assert_eq!(s.last_result.as_deref(), Some("running now"));
    }

    #[test]
    fn task_query_errors_are_not_missing() {
        assert!(parse_task("").is_err());
        assert!(parse_task("probe_complete=schedule\n").is_err());
        assert!(parse_task(&TASK_OK.replace("result=0", "result=oops")).is_err());
    }

    #[test]
    fn task_frequency_drift_counts() {
        let s = parse_task(&TASK_OK.replace("schedule=weekly", "schedule=daily")).unwrap();
        let cur = Current {
            frequency: Some(Frequency::Weekly),
            ..current()
        };
        let p = problems(&s, &cur, None);
        assert_eq!(
            p,
            vec!["drift: the schedule runs daily, but the config sets weekly"]
        );
        assert_eq!(exit_code(&p), 1);
    }

    #[test]
    fn task_probe_names_the_task() {
        let script = TASK_PROBE.replace("TASK_NAME", TASK_NAME);
        assert!(script.contains("-TaskName 'maintain'"));
        assert!(script.contains("CmdletizationQuery_NotFound"));
        assert!(script.trim_end().ends_with("'probe_complete=schedule'"));
    }

    // ------------------------------------------------------------ drift

    fn healthy() -> Snapshot {
        parse_systemd(Some(SERVICE), Some(TIMER), TIMER_OK, SERVICE_OK)
    }

    #[test]
    fn executable_drift() {
        let cur = Current {
            exe: "/home/u/dev/maintain/target/release/maintain".into(),
            ..current()
        };
        let p = problems(&healthy(), &cur, None);
        assert_eq!(p.len(), 1);
        assert!(p[0].starts_with("drift: the schedule runs /home/u/.cargo/bin/maintain"));
        assert!(p[0].ends_with("target/release/maintain"));
    }

    #[test]
    fn path_drift() {
        let cur = Current {
            path: "/home/u/.local/bin:/usr/bin".into(),
            ..current()
        };
        let p = problems(&healthy(), &cur, None);
        assert_eq!(
            p,
            vec![
                "drift: the schedule's PATH differs from yours (only in the schedule: /odd%dir; only in yours: /home/u/.local/bin)"
            ]
        );
        assert_eq!(
            path_diff("/a:/b", "/b:/a"),
            "same folders in a different order"
        );
        assert_eq!(
            path_diff("", "/a:/b:/c:/d:/e"),
            "only in yours: /a, /b, /c and 2 more"
        );
        // Task Scheduler stores no PATH, so there's nothing to drift.
        let task = parse_task(TASK_OK).unwrap();
        assert!(problems(&task, &cur, None).is_empty());
    }

    #[test]
    fn frequency_drift_only_when_configured() {
        // Installed weekly; config unset: an `--every` override is fine.
        assert!(problems(&healthy(), &current(), None).is_empty());
        let same = Current {
            frequency: Some(Frequency::Weekly),
            ..current()
        };
        assert!(problems(&healthy(), &same, None).is_empty());
        let daily = Current {
            frequency: Some(Frequency::Daily),
            ..current()
        };
        assert_eq!(
            problems(&healthy(), &daily, None),
            vec!["drift: the schedule runs weekly, but the config sets daily"]
        );
        let mut odd = healthy();
        odd.frequency = None;
        assert!(problems(&odd, &current(), None).is_empty());
        assert!(problems(&odd, &daily, None)[0].contains("isn't one maintain installs"));
    }

    // ------------------------------------------------------------ runs and exit codes

    #[test]
    fn latest_run_summaries() {
        let mut apt = ok_task("apt");
        apt.skipped = Some("sudo needs a password".into());
        let warn = Finding {
            level: Level::Warn,
            check: "disk".into(),
            message: "/ is 97% full".into(),
        };
        let ok = Finding {
            level: Level::Ok,
            check: "reboot".into(),
            message: "not needed".into(),
        };
        let r = record(1, vec![ok_task("cargo"), apt], vec![warn, ok]);
        let lines = latest_run_lines(&r);
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].ends_with(
                "(unattended): failed (exit 1); 1 of 2 tasks ok; failed: apt; 1 warning"
            ),
            "{}",
            lines[0]
        );
        assert_eq!(lines[1], "warning: disk: / is 97% full");

        let mut clean = record(0, vec![ok_task("cargo")], Vec::new());
        clean.unattended = false;
        let lines = latest_run_lines(&clean);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].ends_with("(started by hand): succeeded; 1 of 1 tasks ok; 0 warnings"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn exit_code_rules() {
        let cur = current();
        let ok_run = record(0, vec![ok_task("cargo")], Vec::new());
        let failed_run = record(1, vec![ok_task("cargo")], Vec::new());
        let mut failed_task = ok_task("apt");
        failed_task.skipped = Some("not found".into());
        let quiet_failure = record(0, vec![failed_task], Vec::new());

        // Healthy, with or without a recorded run.
        assert_eq!(exit_code(&problems(&healthy(), &cur, None)), 0);
        assert_eq!(exit_code(&problems(&healthy(), &cur, Some(&ok_run))), 0);
        // Warnings alone don't fail the status.
        let warned = record(
            0,
            vec![ok_task("cargo")],
            vec![Finding {
                level: Level::Warn,
                check: "disk".into(),
                message: "full".into(),
            }],
        );
        assert_eq!(exit_code(&problems(&healthy(), &cur, Some(&warned))), 0);
        // The latest run failed.
        assert_eq!(
            problems(&healthy(), &cur, Some(&failed_run)),
            vec!["the latest maintain run failed"]
        );
        assert_eq!(
            exit_code(&problems(&healthy(), &cur, Some(&quiet_failure))),
            1
        );
        // Missing.
        let missing = Snapshot::default();
        assert_eq!(problems(&missing, &cur, Some(&ok_run)).len(), 1);
        assert_eq!(exit_code(&problems(&missing, &cur, None)), 1);
        // Disabled.
        let mut disabled = healthy();
        disabled
            .issues
            .push("the timer is inactive, not active".into());
        assert_eq!(exit_code(&problems(&disabled, &cur, None)), 1);
        // Drifted.
        let drifted = Current {
            exe: "/elsewhere/maintain".into(),
            ..current()
        };
        assert_eq!(exit_code(&problems(&healthy(), &drifted, None)), 1);
    }

    #[test]
    fn unquoting() {
        assert_eq!(systemd_unquote("\"a\\\\b\\\"c%%d\""), "a\\b\"c%d");
        assert_eq!(systemd_unquote("/plain/path "), "/plain/path");
        assert_eq!(xml_unescape("a&lt;b&amp;&quot;c&quot;&gt;"), "a<b&\"c\">");
        assert_eq!(
            calendar_frequency("Sun *-*-* 10:00:00"),
            Some(Frequency::Weekly)
        );
        assert_eq!(calendar_frequency("hourly"), None);
    }
}
