//! Orchestrates runs and the read-only subcommands.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use indicatif::{ProgressBar, ProgressStyle};
use jiff::{Timestamp, tz::TimeZone};
use log::{error, info, warn};

use crate::cli::{self, RunArgs};
use crate::config::{self, Config};
use crate::health::{self, Finding};
use crate::inventory::{self, TaskChanges};
use crate::managers::{self, Manager};
use crate::notify;
use crate::platform::Platform;
use crate::runner::{self, DryRun, Event, Report, RunLog, Runner, StepResult, SystemRunner};
use crate::schedule;
use crate::state::{self, Lock, LockError, RunRecord};
use crate::sudoers;
use crate::sys::{self, fmt_ago, fmt_duration};

pub const EXIT_RUNNING: u8 = 3;

pub struct Context {
    pub platform: Platform,
    pub config: Config,
    pub all: Vec<Manager>,
    path_var: OsString,
}

impl Context {
    pub fn schedule_path(&self) -> &std::ffi::OsStr {
        &self.path_var
    }
}

impl Context {
    pub fn load(config_path: Option<&Path>) -> Result<Self, String> {
        let platform = Platform::detect();
        let mut all = managers::builtin(&platform);
        let config = match config_path {
            Some(p) => config::load(p, true)?,
            None => match config::default_path() {
                Some(p) => config::load(&p, false)?,
                None => Config::default(),
            },
        };
        config.apply(&mut all)?;
        Ok(Self {
            platform,
            config,
            all,
            path_var: std::env::var_os("PATH").unwrap_or_default(),
        })
    }

    pub fn locate(&self, m: &Manager) -> Option<PathBuf> {
        self.find(m).ok().flatten()
    }

    fn on_path(&self, m: &Manager) -> Option<PathBuf> {
        if let Some(rel) = m.fixed {
            return self.platform.wsl.then(|| sys::windows_exe(rel)).flatten();
        }
        crate::locate::find(
            &m.program,
            &self.path_var,
            self.platform.wsl,
            m.windows_side,
        )
    }

    /// `Ok(None)`: not installed. `Err`: installed, but not somewhere it may run
    /// as root from. Tasks that use sudo only come from root-owned directories,
    /// whatever PATH says.
    pub fn find(&self, m: &Manager) -> Result<Option<PathBuf>, String> {
        if !m.sudo {
            return Ok(self.on_path(m));
        }
        match crate::locate::find_trusted(&m.program) {
            Ok(p) => Ok(Some(p)),
            Err(why) => match self.on_path(m) {
                Some(p) => Err(format!(
                    "{} found only at {} ({why}); not running it as root",
                    m.program,
                    tilde(&p)
                )),
                None => Ok(None),
            },
        }
    }

    /// `(copy PATH would pick, trusted copy)` for sudo itself and every sudo
    /// task, where they differ. Something placing a program ahead of the system
    /// one is a classic way to hijack root.
    fn shadowed(&self) -> Vec<(PathBuf, PathBuf)> {
        let mut programs: Vec<&str> = vec!["sudo"];
        programs.extend(
            self.all
                .iter()
                .filter(|m| m.sudo)
                .map(|m| m.program.as_str()),
        );
        let mut out: Vec<(PathBuf, PathBuf)> = Vec::new();
        for prog in programs {
            let (Ok(trusted), Some(first)) = (
                crate::locate::find_trusted(prog),
                crate::locate::find(prog, &self.path_var, self.platform.wsl, false),
            ) else {
                continue;
            };
            if let Some(copy) = crate::locate::shadowing_copy(&first, &trusted) {
                if !out.iter().any(|(c, _)| c == &copy) {
                    out.push((copy, trusted));
                }
            }
        }
        out
    }

    fn health_settings(&self) -> health::Settings {
        health::Settings {
            disk_warn_percent: self.config.disk_warn_percent(),
            stale_after_days: self.config.stale_after_days(),
            docker_volume_warn: self.config.docker_volume_warn(),
        }
    }

    /// Default-selected, installed tasks that need sudo, with their static steps
    /// as full argv (no `sudo` prefix). Dynamic ones are returned by name.
    fn sudo_commands(&self) -> (Vec<Vec<String>>, Vec<String>) {
        let mut commands = Vec::new();
        let mut dynamic = Vec::new();
        let defaults = cli::select(&self.all, &RunArgs::default()).unwrap_or_default();
        for m in defaults.iter().filter(|m| m.sudo) {
            let Some(path) = self.locate(m) else { continue };
            if m.dynamic.is_some() {
                dynamic.push(m.name.clone());
            } else {
                commands.extend(
                    m.steps
                        .iter()
                        .map(|s| runner::build_argv(m, &path, s, true)),
                );
            }
        }
        (commands, dynamic)
    }
}

/// `~/x` for paths under the home directory.
fn tilde(p: &Path) -> String {
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(home) if !home.as_os_str().is_empty() && p.starts_with(&home) => {
            format!("~/{}", p.strip_prefix(&home).unwrap_or(p).display())
        }
        _ => p.display().to_string(),
    }
}

fn last_run(dir: Option<&Path>) -> Result<Option<RunRecord>, String> {
    match dir {
        Some(dir) => Ok(state::recent(dir, 1)?.into_iter().next()),
        None => Ok(None),
    }
}

pub fn local_seconds(ts: Timestamp) -> String {
    ts.to_zoned_datetime(TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub fn local(ts: Timestamp) -> String {
    ts.to_zoned_datetime(TimeZone::system())
        .strftime("%Y-%m-%d %H:%M")
        .to_string()
}

// ---------------------------------------------------------------- run

struct Planned {
    m: Manager,
    path: PathBuf,
    steps: Vec<Vec<String>>,
    skip: Option<String>,
    /// Left for a run the user starts; reported, not a failure.
    deferred: bool,
}

/// Adds the tool's release-delay flags to every step. True if a delay applies.
fn apply_delay(m: &Manager, program: &Path, steps: &mut [Vec<String>], days: u32) -> bool {
    let (Some(delay), true) = (m.delay, days > 0) else {
        return false;
    };
    let npm_version = || sys::output(&program.to_string_lossy(), &["--version"]).map(|(_, v)| v);
    match managers::delay_args(delay, days, Timestamp::now(), npm_version) {
        Some(extra) => {
            for s in steps.iter_mut() {
                s.extend(extra.iter().cloned());
            }
            true
        }
        None => false,
    }
}

/// Scheduled runs install dev tools only when they can hold back releases
/// newer than `release_age_days`: that's how worms in npm or PyPI packages
/// spread, within hours of a bad release. rustup's releases are signed.
fn unattended_deferral(m: &Manager, delayed: bool, unattended: bool) -> Option<&'static str> {
    (unattended && m.group == managers::Group::Dev && m.name != "rustup" && !delayed)
        .then_some("left for a run you start: it can't skip brand-new releases")
}

pub fn run(ctx: &Context, a: &RunArgs) -> Result<u8, String> {
    let selected = cli::select(&ctx.all, a)?;
    if a.list {
        print_list(ctx, &selected);
        return Ok(0);
    }

    let state_dir = state::state_dir();
    let _lock = if a.dry_run {
        None
    } else {
        match state_dir.as_deref().map(Lock::acquire) {
            Some(Ok(lock)) => Some(lock),
            Some(Err(LockError::Running(pid))) => {
                error!("another maintain run is in progress (pid {pid})");
                return Ok(EXIT_RUNNING);
            }
            Some(Err(LockError::Io(e))) => {
                return Err(format!("could not take the run lock: {e}"));
            }
            None => None,
        }
    };

    let started = Timestamp::now();
    info!("Platform: {}", ctx.platform.describe());
    let previous = last_run(state_dir.as_deref())?;
    let run_log = match (&state_dir, a.dry_run) {
        (Some(dir), false) => match state::open_log(dir, started) {
            Ok(log) => Some(log),
            Err(e) => {
                warn!("could not create the run log: {e}");
                None
            }
        },
        _ => None,
    };
    let log_path = run_log.as_ref().map(|(_, p)| p.clone());
    if let Some(prev) = &previous {
        info!(
            "Last run {}",
            fmt_ago(started.as_second() - prev.finished.as_second())
        );
    }

    // Locate and work out steps.
    let mut plan = Vec::new();
    for m in selected {
        let path = match ctx.find(&m) {
            Ok(Some(path)) => path,
            Ok(None) => {
                info!("{} not installed, skipping", m.name);
                continue;
            }
            Err(why) => {
                plan.push(Planned {
                    m,
                    path: PathBuf::new(),
                    steps: Vec::new(),
                    skip: Some(why),
                    deferred: false,
                });
                continue;
            }
        };
        let mut steps = m.expand(&path);
        if steps.is_empty() {
            info!("{}: nothing to do", m.name);
            continue;
        }
        let delayed = apply_delay(&m, &path, &mut steps, ctx.config.release_age_days());
        if let Some(why) = unattended_deferral(&m, delayed, a.unattended) {
            let waiting = m.check.and_then(|c| c.run(&path));
            let why = match waiting {
                Some(0) => format!("{why}; no updates waiting"),
                Some(n) => {
                    format!("{why}; {n} update(s) waiting, run maintain yourself to install them")
                }
                None => format!("{why}; run maintain yourself to update it"),
            };
            plan.push(Planned {
                m,
                path,
                steps: Vec::new(),
                skip: Some(why),
                deferred: true,
            });
            continue;
        }
        plan.push(Planned {
            m,
            path,
            steps,
            skip: None,
            deferred: false,
        });
    }

    // sudo: one prompt up front, or (unattended) only what sudoers allows.
    let root = sys::is_root();
    let mut keepalive = None;
    let needs_sudo = |p: &Planned| p.m.sudo && !root && p.skip.is_none();
    if !root && sys::sudo_path().is_none() {
        for p in plan.iter_mut().filter(|p| p.m.sudo && p.skip.is_none()) {
            p.skip = Some("no root-owned sudo found in /usr/bin or /bin".into());
        }
    }
    if !a.dry_run && plan.iter().any(needs_sudo) {
        if a.unattended {
            for p in plan.iter_mut().filter(|p| needs_sudo(p)) {
                let allowed = p
                    .steps
                    .iter()
                    .all(|s| sys::sudo_allows(&runner::build_argv(&p.m, &p.path, s, true)));
                if !allowed {
                    p.skip = Some("needs sudo; run `maintain sudoers install`".into());
                }
            }
        } else {
            info!("Some steps need sudo");
            if sys::sudo_validate() {
                keepalive = Some(sys::SudoKeepAlive::start());
            } else {
                warn!("sudo authentication failed; skipping tasks that need it");
                for p in plan.iter_mut().filter(|p| p.m.sudo && p.skip.is_none()) {
                    p.skip = Some("sudo authentication failed".into());
                }
            }
        }
    }

    let mut runner: Box<dyn Runner> = if a.dry_run {
        Box::new(DryRun { to_stderr: a.json })
    } else {
        Box::new(SystemRunner::new(a.verbose).with_log(run_log.map(|(f, p)| RunLog::new(f, p))))
    };
    let bars = !a.dry_run && !a.json && !a.unattended && std::io::stderr().is_terminal();
    let style = ProgressStyle::with_template(
        "{spinner:.green} {prefix:.bold} [{elapsed_precise}] [{bar:30.cyan/blue}] {pos}/{len} {msg}",
    )
    .map_err(|e| e.to_string())?
    .progress_chars("=> ");

    let mut reports = Vec::new();
    for p in &plan {
        if let Some(why) = &p.skip {
            if p.deferred {
                info!("{}: {why}", p.m.name);
                reports.push(Report::deferred(&p.m.name, p.m.group, why));
            } else {
                warn!("{}: skipped ({why})", p.m.name);
                reports.push(Report::skipped(&p.m.name, p.m.group, why));
            }
            continue;
        }
        if a.dry_run {
            if a.json {
                eprintln!("{}:", p.m.name);
            } else {
                println!("{}:", p.m.name);
            }
            reports.push(runner::run_manager(
                &p.m,
                &p.steps,
                &p.path,
                root,
                runner.as_mut(),
                |_| {},
            ));
            continue;
        }

        let pb = if bars {
            let pb = ProgressBar::new(p.steps.len() as u64)
                .with_style(style.clone())
                .with_prefix(p.m.name.clone());
            pb.enable_steady_tick(Duration::from_millis(120));
            pb
        } else {
            ProgressBar::hidden()
        };
        runner.attach(&pb);

        let mut task =
            || {
                runner::run_manager(&p.m, &p.steps, &p.path, root, runner.as_mut(), |event| {
                    match event {
                        Event::Start(label) => {
                            pb.set_message(label.to_string());
                            if !bars {
                                info!("running {label}");
                            }
                        }
                        Event::Done(label, StepResult::Ok, ms) => {
                            if bars {
                                pb.println(format!("[+] {label} ({})", fmt_duration(ms)));
                            } else {
                                info!("[+] {label} ({})", fmt_duration(ms));
                            }
                            pb.inc(1);
                        }
                        Event::Done(label, StepResult::Failed(why), _) => {
                            if bars {
                                pb.println(format!("[!] {label}"));
                            }
                            pb.suspend(|| error!("{label}: {why}"));
                            pb.inc(1);
                        }
                    }
                })
            };
        let report = match p.m.inventory {
            Some(inv) => runner::with_changes(|| inv.snapshot(&p.path), task),
            None => task(),
        };
        pb.finish_and_clear();
        reports.push(report);
    }
    drop(keepalive);

    let findings = if a.dry_run {
        Vec::new()
    } else {
        health::run_all(
            &ctx.platform,
            &ctx.health_settings(),
            previous.map(|r| r.finished),
        )
    };

    let exit_code = u8::from(reports.iter().any(Report::is_problem));
    let record = RunRecord {
        started,
        finished: Timestamp::now(),
        platform: ctx.platform.describe(),
        unattended: a.unattended,
        dry_run: a.dry_run,
        tasks: reports,
        findings,
        exit_code,
        log: log_path,
    };

    if !a.dry_run {
        if let Some(dir) = &state_dir {
            if let Err(e) = state::save(dir, &record, ctx.config.history_keep()) {
                warn!("could not save run history: {e}");
            }
        }
    }

    if a.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&record).map_err(|e| e.to_string())?
        );
    } else if !a.dry_run {
        print_record(&record, false);
    }

    let mode = if a.no_notify || a.dry_run {
        notify::Mode::Never
    } else {
        ctx.config.notify.unwrap_or(if a.unattended {
            notify::Mode::Failure
        } else {
            notify::Mode::Never
        })
    };
    if notify::should_notify(mode, &record) {
        if let Err(e) = notify::send(
            &ctx.platform,
            &notify::title(&record),
            &notify::body(&record),
        ) {
            warn!("could not send notification: {e}");
        }
    }

    Ok(exit_code)
}

fn print_list(ctx: &Context, selected: &[Manager]) {
    println!("Platform: {}\n", ctx.platform.describe());
    let w = name_width(ctx.all.iter().map(|m| m.name.as_str()));
    println!("{:<w$}{:<10}{:<6}PATH", "TASK", "GROUP", "RUNS");
    for m in &ctx.all {
        let runs = if selected.iter().any(|s| s.name == m.name) {
            "yes"
        } else {
            "no"
        };
        let path = ctx
            .locate(m)
            .map_or_else(|| "not found".into(), |p| p.display().to_string());
        println!("{:<w$}{:<10}{runs:<6}{path}", m.name, m.group.name());
    }
}

/// Column width that fits the longest name plus a gap, and never narrower than 16.
fn name_width<'a>(names: impl Iterator<Item = &'a str>) -> usize {
    names
        .map(|n| n.chars().count() + 2)
        .max()
        .unwrap_or(0)
        .max(16)
}

fn print_record(r: &RunRecord, header: bool) {
    print!("{}", render_record(r, header));
}

/// Changes listed per task in a run summary before pointing at `maintain changes`.
const CHANGES_SHOWN: usize = 10;

fn render_record(r: &RunRecord, header: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if header {
        let _ = writeln!(
            out,
            "Run at {}{}{}, took {}",
            local(r.started),
            if r.unattended { " (scheduled)" } else { "" },
            if r.dry_run { " (dry run)" } else { "" },
            fmt_duration(r.duration_ms())
        );
    }
    let _ = writeln!(out, "\nSummary");
    if r.tasks.is_empty() {
        let _ = writeln!(out, "  nothing ran");
    }
    let w = name_width(r.tasks.iter().map(|t| t.name.as_str()));
    for t in &r.tasks {
        let status = match &t.skipped {
            Some(why) if t.deferred => format!("not run: {why}"),
            Some(why) => format!("skipped ({why})"),
            None if t.failed() == 0 => format!("{} ok", t.ok()),
            None => format!("{} ok, {} failed", t.ok(), t.failed()),
        };
        let time = if t.skipped.is_some() {
            String::new()
        } else {
            fmt_duration(t.ms())
        };
        let changed = match &t.changes {
            Some(TaskChanges::Recorded(c)) if !c.is_empty() => c.summary(),
            Some(TaskChanges::Unavailable(_)) => "changes unavailable".into(),
            _ => String::new(),
        };
        let line = format!("  {:<w$}{status:<24}{time:<10}{changed}", t.name);
        let _ = writeln!(out, "{}", line.trim_end());
        for s in t.steps.iter().filter(|s| !s.ok) {
            if let Some(e) = &s.error {
                let last = e.lines().last().unwrap_or(e);
                let _ = writeln!(out, "      {}: {}", s.command, sys::sanitize(last));
            }
        }
    }
    let changed: Vec<&Report> = r
        .tasks
        .iter()
        .filter(|t| match &t.changes {
            Some(TaskChanges::Recorded(c)) => !c.is_empty(),
            Some(TaskChanges::Unavailable(_)) => true,
            None => false,
        })
        .collect();
    if !changed.is_empty() {
        let _ = writeln!(out, "\nChanges");
        for t in changed {
            match &t.changes {
                Some(TaskChanges::Recorded(c)) => {
                    let _ = writeln!(out, "  {}", t.name);
                    let lines = c.lines();
                    for l in lines.iter().take(CHANGES_SHOWN) {
                        let _ = writeln!(out, "    {}", sys::sanitize(l));
                    }
                    if lines.len() > CHANGES_SHOWN {
                        let _ = writeln!(
                            out,
                            "    …and {} more (`maintain changes`)",
                            lines.len() - CHANGES_SHOWN
                        );
                    }
                }
                Some(TaskChanges::Unavailable(why)) => {
                    let _ = writeln!(
                        out,
                        "  {}: changes unavailable: {}",
                        t.name,
                        sys::sanitize(why)
                    );
                }
                None => {}
            }
        }
    }
    let warnings: Vec<&Finding> = r.findings.iter().filter(|f| f.is_warn()).collect();
    if !warnings.is_empty() {
        let _ = writeln!(out, "\nNeeds attention");
        for f in warnings {
            let _ = writeln!(out, "  ! {}", f.message);
        }
    }
    if let Some(log) = &r.log {
        let _ = writeln!(out, "\nLog: {}", tilde(log));
    }
    out
}

// ---------------------------------------------------------------- subcommands

pub fn doctor(ctx: &Context, json: bool, notify_flag: bool) -> Result<u8, String> {
    let previous = last_run(state::state_dir().as_deref())?;
    let mut findings = health::run_all(
        &ctx.platform,
        &ctx.health_settings(),
        previous.map(|r| r.finished),
    );

    for (copy, trusted) in ctx.shadowed() {
        findings.push(Finding::warn(
            "path shadowing",
            format!(
                "{} comes before {} on PATH; maintain ignores it for sudo, but check where it came from",
                tilde(&copy),
                trusted.display()
            ),
        ));
    }

    if schedule::backend(&ctx.platform).is_some() {
        let scheduled = schedule::is_installed(&ctx.platform);
        findings.push(Finding::ok(
            "schedule",
            if scheduled {
                "scheduled runs installed"
            } else {
                "not scheduled (`maintain schedule install`)"
            },
        ));
        if scheduled && !sys::is_root() {
            let (commands, _) = ctx.sudo_commands();
            if !commands.is_empty() {
                let missing = commands.iter().filter(|c| !sys::sudo_allows(c)).count();
                findings.push(if missing == 0 {
                    Finding::ok("sudo", "sudoers rule covers scheduled sudo steps")
                } else {
                    Finding::warn(
                        "sudo",
                        format!(
                            "{missing} sudo step(s) aren't allowed unattended, so scheduled runs will skip them (`maintain sudoers install`)"
                        ),
                    )
                });
            }
            if Path::new(sudoers::PATH).exists() {
                let listing = sys::output(&sys::sudo_program(), &["-n", "-ll"]);
                if let Some(installed) =
                    listing.and_then(|(_, out)| sudoers::parse_installed(&out, sudoers::PATH))
                {
                    for problem in sudoers::audit(&installed, &commands, sys::trusted_root_path) {
                        findings.push(Finding::warn("sudoers rule", problem));
                    }
                }
            }
        }
    }

    let warnings: Vec<&Finding> = findings.iter().filter(|f| f.is_warn()).collect();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&findings).map_err(|e| e.to_string())?
        );
    } else {
        let w = name_width(findings.iter().map(|f| f.check.as_str()));
        for f in &findings {
            let mark = if f.is_warn() { "!" } else { "✓" };
            println!("{mark} {:<w$}{}", f.check, f.message);
        }
    }

    if notify_flag {
        let (title, body) = if warnings.is_empty() {
            (
                "maintain: all good".to_string(),
                "No problems found".to_string(),
            )
        } else {
            (
                "maintain: needs attention".to_string(),
                warnings
                    .iter()
                    .map(|f| f.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        };
        notify::send(&ctx.platform, &title, &body)?;
    }
    Ok(doctor_exit_code(&findings))
}

fn doctor_exit_code(findings: &[Finding]) -> u8 {
    u8::from(findings.iter().any(Finding::is_warn))
}

pub fn last(json: bool, show_log: bool) -> Result<u8, String> {
    let Some(r) = last_run(state::state_dir().as_deref())? else {
        println!("No runs recorded yet.");
        return Ok(0);
    };
    if show_log {
        let Some(path) = &r.log else {
            println!("The latest run kept no log.");
            return Ok(0);
        };
        return match std::fs::read(path) {
            Ok(bytes) => {
                print!("{}", sys::sanitize_log(&String::from_utf8_lossy(&bytes)));
                Ok(0)
            }
            Err(e) => Err(format!("{}: {e}", path.display())),
        };
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&r).map_err(|e| e.to_string())?
        );
    } else {
        print_record(&r, true);
    }
    Ok(0)
}

/// Runs to read for `maintain changes`; more than history ever keeps.
const ALL_RUNS: usize = 100_000;

/// `7d` → 7 days. Only days, to keep it simple to type.
fn parse_days(since: &str) -> Result<i64, String> {
    since
        .strip_suffix('d')
        .and_then(|n| n.parse::<i64>().ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("--since takes a number of days such as 7d, not {since:?}"))
}

#[derive(serde::Serialize)]
struct ChangeEntry<'a> {
    started: Timestamp,
    unattended: bool,
    task: &'a str,
    #[serde(flatten)]
    changes: &'a TaskChanges,
}

/// The recorded changes in `runs` (newest first) since `cutoff`, optionally
/// only for packages whose name contains `package`.
fn change_entries<'a>(
    runs: &'a [RunRecord],
    cutoff: Timestamp,
    package: Option<&str>,
) -> Vec<(ChangeEntry<'a>, Option<inventory::Changes>)> {
    let mut out = Vec::new();
    for r in runs.iter().filter(|r| r.started >= cutoff && !r.dry_run) {
        for t in &r.tasks {
            let Some(changes) = &t.changes else { continue };
            let filtered = match (changes, package) {
                (TaskChanges::Recorded(c), Some(p)) => Some(c.matching(p)),
                (TaskChanges::Recorded(c), None) => Some(c.clone()),
                (TaskChanges::Unavailable(_), Some(_)) => continue,
                (TaskChanges::Unavailable(_), None) => None,
            };
            if filtered.as_ref().is_some_and(inventory::Changes::is_empty) {
                continue;
            }
            out.push((
                ChangeEntry {
                    started: r.started,
                    unattended: r.unattended,
                    task: &t.name,
                    changes,
                },
                filtered,
            ));
        }
    }
    out
}

fn render_changes(entries: &[(ChangeEntry, Option<inventory::Changes>)]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let mut current = None;
    for (e, filtered) in entries {
        if current != Some(e.started) {
            current = Some(e.started);
            let _ = writeln!(
                out,
                "{}{}",
                local(e.started),
                if e.unattended { " (scheduled)" } else { "" }
            );
        }
        match (filtered, e.changes) {
            (Some(c), _) => {
                let _ = writeln!(out, "  {}: {}", e.task, c.summary());
                for l in c.lines() {
                    let _ = writeln!(out, "    {}", sys::sanitize(&l));
                }
            }
            (None, TaskChanges::Unavailable(why)) => {
                let _ = writeln!(
                    out,
                    "  {}: changes unavailable: {}",
                    e.task,
                    sys::sanitize(why)
                );
            }
            (None, TaskChanges::Recorded(_)) => {}
        }
    }
    out
}

pub fn changes(since: &str, package: Option<&str>, json: bool) -> Result<u8, String> {
    let days = parse_days(since)?;
    let Some(dir) = state::state_dir() else {
        return Err("can't find the state directory (HOME not set)".into());
    };
    let runs = state::recent(&dir, ALL_RUNS)?;
    let cutoff = Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_hours(days * 24))
        .map_err(|e| e.to_string())?;
    let entries = change_entries(&runs, cutoff, package);
    if json {
        let list: Vec<&ChangeEntry> = entries.iter().map(|(e, _)| e).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&list).map_err(|e| e.to_string())?
        );
    } else if entries.is_empty() {
        println!(
            "No package changes recorded in the last {days} day{}{}.",
            if days == 1 { "" } else { "s" },
            package.map_or_else(String::new, |p| format!(" for {p:?}"))
        );
    } else {
        print!("{}", render_changes(&entries));
    }
    Ok(0)
}

pub fn history(n: usize) -> Result<u8, String> {
    let Some(dir) = state::state_dir() else {
        return Err("can't find the state directory (HOME not set)".into());
    };
    let runs = state::recent(&dir, n)?;
    if runs.is_empty() {
        println!("No runs recorded yet.");
    }
    for r in runs {
        let mut parts = vec![format!("{} ok", r.ok_tasks())];
        if r.failed_tasks() > 0 {
            parts.push(format!("{} failed", r.failed_tasks()));
        }
        if r.warnings() > 0 {
            parts.push(format!("{} warning(s)", r.warnings()));
        }
        println!(
            "{}  {:<10} {:<32} {}",
            local(r.started),
            if r.unattended { "scheduled" } else { "manual" },
            parts.join(", "),
            fmt_duration(r.duration_ms())
        );
    }
    Ok(0)
}

pub fn schedule_install(
    ctx: &Context,
    every: Option<schedule::Frequency>,
    print: bool,
) -> Result<u8, String> {
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| format!("can't find this executable: {e}"))?;
    if exe.components().any(|c| c.as_os_str() == "target") {
        warn!(
            "{} looks like a build directory; run `cargo install --path .` and schedule the installed copy",
            exe.display()
        );
    }
    let log = state::state_dir()
        .ok_or("can't find the state directory (HOME not set)")?
        .join("scheduled.log");
    let path_env = std::env::var("PATH").unwrap_or_default();
    schedule::install(
        &ctx.platform,
        &schedule::InstallOptions {
            freq: every.or(ctx.config.schedule.frequency).unwrap_or_default(),
            exe: &exe,
            path_env: &path_env,
            log: &log,
            print,
        },
    )?;
    if !print && !sys::is_root() && !ctx.sudo_commands().0.is_empty() {
        println!(
            "Some tasks need sudo. Run `maintain sudoers install` so scheduled runs can do them; otherwise they're skipped."
        );
    }
    Ok(0)
}

pub fn sudoers_render(ctx: &Context) -> Result<String, String> {
    let user = sys::user_name().ok_or("can't determine the user name")?;
    let (commands, dynamic) = ctx.sudo_commands();
    sudoers::render(&user, &commands, &dynamic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_warnings_set_failure_exit_code() {
        assert_eq!(
            doctor_exit_code(&[Finding::warn("probe", "unavailable")]),
            1
        );
        assert_eq!(doctor_exit_code(&[Finding::ok("probe", "complete")]), 0);
    }

    #[test]
    fn unattended_dev_tool_policy() {
        let ms = managers::builtin(&crate::platform::Platform::test_linux("ID=ubuntu", false));
        let get = |n: &str| ms.iter().find(|m| m.name == n).unwrap();
        // A tool whose delay applied runs; rustup always runs; others wait.
        assert_eq!(unattended_deferral(get("npm-global"), true, true), None);
        assert!(
            unattended_deferral(get("npm-global"), false, true).is_some(),
            "npm too old for a delay"
        );
        assert_eq!(unattended_deferral(get("rustup"), false, true), None);
        for n in ["pipx", "cargo-update", "mise"] {
            assert!(unattended_deferral(get(n), false, true).is_some(), "{n}");
            assert_eq!(
                unattended_deferral(get(n), false, false),
                None,
                "{n} interactive"
            );
        }
        assert_eq!(unattended_deferral(get("apt"), false, true), None);

        let uv = get("uv-tools");
        let mut steps = uv.steps.clone();
        assert!(apply_delay(uv, Path::new("/usr/bin/uv"), &mut steps, 3));
        assert!(steps[0].contains(&"--exclude-newer".to_string()));
        let mut steps = uv.steps.clone();
        assert!(!apply_delay(uv, Path::new("/usr/bin/uv"), &mut steps, 0));
        assert_eq!(steps, uv.steps);
    }

    #[test]
    fn tilde_paths() {
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let p = PathBuf::from(home).join(".local/bin/apt-get");
            assert_eq!(tilde(&p), "~/.local/bin/apt-get");
        }
        assert_eq!(tilde(Path::new("/usr/bin/x")), "/usr/bin/x");
    }

    fn change_record(started_s: i64, changes: Vec<(&str, Option<TaskChanges>)>) -> RunRecord {
        RunRecord {
            started: Timestamp::from_second(started_s).unwrap(),
            finished: Timestamp::from_second(started_s + 60).unwrap(),
            platform: "Linux (ubuntu)".into(),
            unattended: true,
            dry_run: false,
            tasks: changes
                .into_iter()
                .map(|(name, c)| Report {
                    name: name.into(),
                    group: managers::Group::Updates,
                    steps: vec![runner::StepRecord {
                        command: format!("{name} upgrade"),
                        ok: true,
                        ms: 1000,
                        error: None,
                    }],
                    skipped: None,
                    deferred: false,
                    changes: c,
                })
                .collect(),
            findings: Vec::new(),
            exit_code: 0,
            log: None,
        }
    }

    fn updates(n: usize) -> inventory::Changes {
        inventory::Changes {
            updated: (0..n)
                .map(|i| inventory::Update {
                    name: format!("pkg{i:02}"),
                    from: "1".into(),
                    to: "2".into(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn summary_shows_changes_and_the_log() {
        let mut r = change_record(
            1_800_000_000,
            vec![
                ("apt", Some(TaskChanges::Recorded(updates(12)))),
                (
                    "npm-global",
                    Some(TaskChanges::Unavailable("npm ls failed".into())),
                ),
                (
                    "rustup",
                    Some(TaskChanges::Recorded(inventory::Changes::default())),
                ),
                ("journal", None),
            ],
        );
        r.log = Some(PathBuf::from("/tmp/x/run-1.log"));
        let out = render_record(&r, false);
        let apt = out
            .lines()
            .find(|l| l.trim_start().starts_with("apt"))
            .unwrap();
        assert!(apt.ends_with("12 updated"), "{apt}");
        let npm = out
            .lines()
            .find(|l| l.trim_start().starts_with("npm-global"))
            .unwrap();
        assert!(npm.ends_with("changes unavailable"), "{npm}");
        let rustup = out
            .lines()
            .find(|l| l.trim_start().starts_with("rustup"))
            .unwrap();
        assert!(rustup.ends_with("1s"), "no changes, no note: {rustup}");

        let changes = out.split("\nChanges\n").nth(1).unwrap();
        assert!(changes.contains("    pkg00 1 → 2"));
        assert!(changes.contains("    pkg09 1 → 2"));
        assert!(!changes.contains("pkg10"));
        assert!(changes.contains("…and 2 more (`maintain changes`)"));
        assert!(changes.contains("  npm-global: changes unavailable: npm ls failed"));
        assert!(!changes.contains("rustup") && !changes.contains("journal"));
        assert!(out.trim_end().ends_with("Log: /tmp/x/run-1.log"));

        let quiet = change_record(1_800_000_000, vec![("journal", None)]);
        let out = render_record(&quiet, false);
        assert!(!out.contains("Changes") && !out.contains("Log:"));
    }

    #[test]
    fn changes_filter_by_date_and_package() {
        let ssl = |from: &str, to: &str| {
            TaskChanges::Recorded(inventory::Changes {
                updated: vec![
                    inventory::Update {
                        name: "openssl".into(),
                        from: from.into(),
                        to: to.into(),
                    },
                    inventory::Update {
                        name: "curl".into(),
                        from: "8.5".into(),
                        to: "8.6".into(),
                    },
                ],
                ..Default::default()
            })
        };
        let mut dry = change_record(1_800_000_300, vec![("apt", Some(ssl("0", "9")))]);
        dry.dry_run = true;
        let runs = vec![
            dry,
            change_record(1_800_000_200, vec![("apt", Some(ssl("3.0.14", "3.0.15")))]),
            change_record(
                1_800_000_100,
                vec![(
                    "npm-global",
                    Some(TaskChanges::Unavailable("npm ls failed".into())),
                )],
            ),
            change_record(1_700_000_000, vec![("apt", Some(ssl("3.0.12", "3.0.13")))]),
        ];
        let cutoff = Timestamp::from_second(1_799_000_000).unwrap();

        let all = change_entries(&runs, cutoff, None);
        assert_eq!(all.len(), 2, "dry runs and old runs are left out");
        let text = render_changes(&all);
        assert!(
            text.contains("  apt: 2 updated\n    openssl 3.0.14 → 3.0.15\n    curl 8.5 → 8.6"),
            "{text}"
        );
        assert!(text.contains("  npm-global: changes unavailable: npm ls failed"));
        assert!(!text.contains("3.0.13"));

        let ssl_only = change_entries(&runs, cutoff, Some("SSL"));
        assert_eq!(ssl_only.len(), 1);
        let text = render_changes(&ssl_only);
        assert!(
            text.contains("apt: 1 updated") && !text.contains("curl"),
            "{text}"
        );

        assert!(change_entries(&runs, cutoff, Some("zzz")).is_empty());
        let json = serde_json::to_value(&all[0].0).unwrap();
        assert_eq!(json["task"], "apt");
        assert_eq!(json["recorded"]["updated"][0]["name"], "openssl");
    }

    #[test]
    fn since_takes_days() {
        assert_eq!(parse_days("7d").unwrap(), 7);
        assert_eq!(parse_days("30d").unwrap(), 30);
        for bad in ["7", "0d", "-1d", "2w", "d"] {
            assert!(parse_days(bad).is_err(), "{bad}");
        }
    }
}
