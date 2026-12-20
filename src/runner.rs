//! Runs a task's steps and records the results.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use indicatif::ProgressBar;
use serde::{Deserialize, Serialize};

use crate::inventory::{Packages, TaskChanges, diff};
use crate::managers::{Group, Manager};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepResult {
    Ok,
    Failed(String),
}

pub trait Runner {
    fn run(&mut self, argv: &[String]) -> StepResult;
    /// Gives the runner the current bar so it can suspend it around live output.
    fn attach(&mut self, _bar: &ProgressBar) {}
}

/// The full command line for one step. Sudo steps use `sudo -n`: the password is
/// asked for once up front (or a sudoers rule allows it), so a step never stops to prompt.
pub fn build_argv(m: &Manager, program: &Path, args: &[String], root: bool) -> Vec<String> {
    let mut argv = Vec::with_capacity(args.len() + 3);
    if m.sudo && !root {
        argv.push(crate::sys::sudo_program());
        argv.push("-n".into());
    }
    argv.push(program.to_string_lossy().into_owned());
    argv.extend(args.iter().cloned());
    argv
}

/// Shell-style rendering for display.
pub fn display(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if a.is_empty() || a.contains(|c: char| c.is_whitespace() || "'\"$\\".contains(c)) {
                format!("'{}'", a.replace('\'', r"'\''"))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A run's private output log. Steps stop being logged once it passes
/// [`LOG_CAP`]; the run itself carries on.
pub struct RunLog {
    file: File,
    path: PathBuf,
    cap: u64,
    full: bool,
}

pub const LOG_CAP: u64 = 10 * 1024 * 1024;

/// Lines of a failed step's output kept as its error.
const ERROR_TAIL: usize = 5;

impl RunLog {
    pub fn new(file: File, path: PathBuf) -> Self {
        Self {
            file,
            path,
            cap: LOG_CAP,
            full: false,
        }
    }

    fn header(&mut self, argv: &[String]) -> std::io::Result<()> {
        let now = crate::run::local_seconds(jiff::Timestamp::now());
        writeln!(self.file, "\n== {}  ({now})", display(argv))
    }

    fn end(&mut self) -> std::io::Result<u64> {
        self.file.seek(SeekFrom::End(0))
    }

    /// The last lines written since `from`.
    fn tail(&self, from: u64) -> String {
        let mut text = String::new();
        if let Ok(mut f) = File::open(&self.path) {
            if f.seek(SeekFrom::Start(from)).is_ok() {
                let _ = f.take(LOG_CAP).read_to_string(&mut text);
            }
        }
        last_lines(&text, ERROR_TAIL)
    }
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim().lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn failed(status: std::process::ExitStatus, tail: &str) -> StepResult {
    StepResult::Failed(if tail.is_empty() {
        format!("exited with {status}")
    } else {
        format!("exited with {status}: {tail}")
    })
}

pub struct SystemRunner {
    pub verbose: bool,
    bar: Option<ProgressBar>,
    log: Option<RunLog>,
}

impl SystemRunner {
    pub fn new(verbose: bool) -> Self {
        Self {
            verbose,
            bar: None,
            log: None,
        }
    }

    /// Sends each step's output to `log` instead of discarding it.
    pub fn with_log(mut self, log: Option<RunLog>) -> Self {
        self.log = log;
        self
    }

    /// Runs `cmd` with its stdout and stderr appended to the log, in order.
    fn run_logged(&mut self, mut cmd: Command, argv: &[String]) -> Option<StepResult> {
        let log = self.log.as_mut().filter(|l| !l.full)?;
        log.header(argv).ok()?;
        let from = log.end().ok()?;
        let (out, err) = (log.file.try_clone().ok()?, log.file.try_clone().ok()?);
        let status = cmd.stdin(Stdio::null()).stdout(out).stderr(err).status();
        if log.end().is_ok_and(|end| end >= log.cap) {
            let _ = writeln!(
                log.file,
                "\n== log truncated at {} MiB; later steps aren't logged",
                log.cap / (1024 * 1024)
            );
            log.full = true;
        }
        Some(match status {
            Ok(s) if s.success() => StepResult::Ok,
            Ok(s) => failed(s, &log.tail(from)),
            Err(e) => StepResult::Failed(format!("failed to start: {e}")),
        })
    }
}

impl Runner for SystemRunner {
    fn attach(&mut self, bar: &ProgressBar) {
        self.bar = Some(bar.clone());
    }

    fn run(&mut self, argv: &[String]) -> StepResult {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);

        if self.verbose {
            if let Some(log) = self.log.as_mut().filter(|l| !l.full) {
                let _ = log.header(argv).and_then(|_| {
                    writeln!(log.file, "(output shown live with --verbose, not logged)")
                });
            }
            let status = match &self.bar {
                Some(bar) => bar.suspend(|| cmd.status()),
                None => cmd.status(),
            };
            return match status {
                Ok(s) if s.success() => StepResult::Ok,
                Ok(s) => StepResult::Failed(format!("exited with {s}")),
                Err(e) => StepResult::Failed(format!("failed to start: {e}")),
            };
        }

        if self.log.as_ref().is_some_and(|l| !l.full) {
            if let Some(result) = self.run_logged(cmd, argv) {
                return result;
            }
            // The log couldn't be written: run as if there were none.
            cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..]);
        }

        match cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(out) if out.status.success() => StepResult::Ok,
            Ok(out) => failed(
                out.status,
                &last_lines(&String::from_utf8_lossy(&out.stderr), ERROR_TAIL),
            ),
            Err(e) => StepResult::Failed(format!("failed to start: {e}")),
        }
    }
}

/// Prints each command instead of running it.
pub struct DryRun {
    pub to_stderr: bool,
}

impl Runner for DryRun {
    fn run(&mut self, argv: &[String]) -> StepResult {
        if self.to_stderr {
            eprintln!("  {}", display(argv));
        } else {
            println!("  {}", display(argv));
        }
        StepResult::Ok
    }
}

pub enum Event<'a> {
    Start(&'a str),
    Done(&'a str, &'a StepResult, u64),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRecord {
    pub command: String,
    pub ok: bool,
    pub ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub name: String,
    pub group: Group,
    pub steps: Vec<StepRecord>,
    /// Set when the task was selected and found but could not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// Skipped on purpose (a dev tool left for a run you start yourself), so
    /// not a problem.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred: bool,
    /// What the task changed; `None` when it has no package listing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<TaskChanges>,
}

impl Report {
    pub fn skipped(name: &str, group: Group, reason: &str) -> Self {
        Self {
            name: name.into(),
            group,
            steps: Vec::new(),
            skipped: Some(reason.into()),
            deferred: false,
            changes: None,
        }
    }

    pub fn deferred(name: &str, group: Group, reason: &str) -> Self {
        Self {
            deferred: true,
            ..Self::skipped(name, group, reason)
        }
    }

    pub fn ok(&self) -> usize {
        self.steps.iter().filter(|s| s.ok).count()
    }

    pub fn failed(&self) -> usize {
        self.steps.len() - self.ok()
    }

    pub fn ms(&self) -> u64 {
        self.steps.iter().map(|s| s.ms).sum()
    }

    pub fn is_problem(&self) -> bool {
        (self.skipped.is_some() && !self.deferred) || self.failed() > 0
    }
}

/// Human-readable step label: the task name and its arguments, without
/// `-o <option>` pairs (apt's tuning flags) to keep summaries short.
pub fn label(name: &str, args: &[String]) -> String {
    // A PowerShell task's script is too long to show; its name says what it does.
    if args.first().is_some_and(|a| a == "-NoProfile") {
        return name.to_string();
    }
    let mut shown = vec![name];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "-o" {
            it.next();
        } else {
            shown.push(a);
        }
    }
    shown.join(" ")
}

/// Runs `steps` for `m`, continuing past failures.
pub fn run_manager(
    m: &Manager,
    steps: &[Vec<String>],
    program: &Path,
    root: bool,
    runner: &mut dyn Runner,
    mut on_event: impl FnMut(Event),
) -> Report {
    let mut report = Report {
        name: m.name.clone(),
        group: m.group,
        steps: Vec::with_capacity(steps.len()),
        skipped: None,
        deferred: false,
        changes: None,
    };
    for args in steps {
        let label = label(&m.name, args);
        on_event(Event::Start(&label));
        let start = Instant::now();
        let result = runner.run(&build_argv(m, program, args, root));
        let ms = start.elapsed().as_millis() as u64;
        on_event(Event::Done(&label, &result, ms));
        report.steps.push(StepRecord {
            command: label,
            ok: result == StepResult::Ok,
            ms,
            error: match result {
                StepResult::Ok => None,
                StepResult::Failed(why) => Some(why),
            },
        });
    }
    report
}

/// Runs `task` between two package listings and records the difference.
/// A listing that fails leaves the changes unavailable, never the task failed.
pub fn with_changes(
    mut snapshot: impl FnMut() -> Result<Packages, String>,
    task: impl FnOnce() -> Report,
) -> Report {
    let before = snapshot();
    let mut report = task();
    let changes = before.and_then(|b| snapshot().map(|a| diff(&b, &a)));
    report.changes = Some(match changes {
        Ok(c) => TaskChanges::Recorded(c),
        Err(why) => TaskChanges::Unavailable(why),
    });
    report
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[derive(Default)]
    pub struct Recorder {
        pub calls: Vec<Vec<String>>,
        pub fail_on: Option<usize>,
    }

    impl Runner for Recorder {
        fn run(&mut self, argv: &[String]) -> StepResult {
            self.calls.push(argv.to_vec());
            if self.fail_on == Some(self.calls.len() - 1) {
                StepResult::Failed("boom".into())
            } else {
                StepResult::Ok
            }
        }
    }

    fn apt() -> Manager {
        crate::managers::builtin(&crate::platform::Platform::test_linux("ID=ubuntu", false))
            .into_iter()
            .find(|m| m.name == "apt")
            .unwrap()
    }

    #[test]
    fn sudo_prefix_and_order() {
        let m = apt();
        let mut r = Recorder::default();
        let report = run_manager(
            &m,
            &m.steps,
            Path::new("/usr/bin/apt-get"),
            false,
            &mut r,
            |_| {},
        );
        assert_eq!(
            r.calls[0],
            [
                crate::sys::sudo_program().as_str(),
                "-n",
                "/usr/bin/apt-get",
                "-o",
                "DPkg::Lock::Timeout=600",
                "update"
            ]
        );
        assert!(r.calls[0][0].starts_with('/'), "sudo by absolute path");
        assert!(r.calls[1].ends_with(&["upgrade".into(), "--with-new-pkgs".into(), "-y".into()]));
        assert!(r.calls[1].contains(&"Dpkg::Options::=--force-confold".into()));
        assert!(!r.calls.iter().flatten().any(|a| a == "dist-upgrade"));
        assert_eq!(r.calls.len(), 4);
        assert_eq!((report.ok(), report.failed()), (4, 0));
        assert_eq!(report.steps[1].command, "apt upgrade --with-new-pkgs -y");
        assert_eq!(report.group, Group::Updates);
    }

    #[test]
    fn root_skips_sudo() {
        let m = apt();
        let mut r = Recorder::default();
        run_manager(
            &m,
            &m.steps,
            Path::new("/usr/bin/apt-get"),
            true,
            &mut r,
            |_| {},
        );
        assert_eq!(r.calls[0][0], "/usr/bin/apt-get");
        assert!(!r.calls.iter().flatten().any(|a| a.ends_with("sudo")));
    }

    #[test]
    fn failure_continues_and_is_recorded() {
        let m = apt();
        let mut r = Recorder {
            fail_on: Some(0),
            ..Default::default()
        };
        let mut done = 0;
        let report = run_manager(&m, &m.steps, Path::new("apt-get"), true, &mut r, |e| {
            if let Event::Done(..) = e {
                done += 1;
            }
        });
        assert_eq!((report.ok(), report.failed(), done), (3, 1, 4));
        assert_eq!(report.steps[0].error.as_deref(), Some("boom"));
        assert!(report.is_problem());
        assert!(Report::skipped("x", Group::Dev, "why").is_problem());
        assert!(!Report::deferred("x", Group::Dev, "later").is_problem());
    }

    #[test]
    fn labels_hide_apt_options() {
        let args: Vec<String> = ["-o", "A=1", "upgrade", "-y"].map(String::from).to_vec();
        assert_eq!(label("apt", &args), "apt upgrade -y");
        assert_eq!(label("x", &[]), "x");
        let ps: Vec<String> = [
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-Thing; ...",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(label("defender-scan", &ps), "defender-scan");
    }

    #[test]
    fn display_quotes() {
        let argv: Vec<String> = ["/mnt/c/Program Files/x.exe", "a", "it's"]
            .map(String::from)
            .to_vec();
        assert_eq!(display(&argv), r"'/mnt/c/Program Files/x.exe' a 'it'\''s'");
    }

    fn report(name: &str) -> Report {
        Report::skipped(name, Group::Updates, "x")
    }

    fn pkgs(pairs: &[(&str, &str)]) -> Packages {
        pairs
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn changes_are_recorded_around_the_task() {
        let mut snaps = vec![
            Ok(pkgs(&[("openssl", "3.0.13")])),
            Ok(pkgs(&[("openssl", "3.0.15")])),
        ]
        .into_iter();
        let mut ran = false;
        let r = with_changes(
            || snaps.next().unwrap(),
            || {
                ran = true;
                report("apt")
            },
        );
        assert!(ran);
        let Some(TaskChanges::Recorded(c)) = r.changes else {
            panic!("{:?}", r.changes)
        };
        assert_eq!(c.lines(), ["openssl 3.0.13 → 3.0.15"]);
    }

    #[test]
    fn a_failed_listing_leaves_changes_unavailable() {
        // Before fails: the task still runs, and no second listing is taken.
        let mut calls = 0;
        let r = with_changes(
            || {
                calls += 1;
                Err("dpkg-query not found".to_string())
            },
            || report("apt"),
        );
        assert_eq!(calls, 1);
        assert_eq!(
            r.changes,
            Some(TaskChanges::Unavailable("dpkg-query not found".into()))
        );
        assert_eq!(
            r.skipped.as_deref(),
            Some("x"),
            "the task's own result is kept"
        );

        // After fails.
        let mut snaps = vec![Ok(Packages::new()), Err("boom".to_string())].into_iter();
        let r = with_changes(|| snaps.next().unwrap(), || report("apt"));
        assert_eq!(r.changes, Some(TaskChanges::Unavailable("boom".into())));
    }

    #[cfg(unix)]
    fn log_runner(dir: &Path, cap: u64) -> (SystemRunner, PathBuf) {
        let path = dir.join("run.log");
        let file = File::create(&path).unwrap();
        let mut log = RunLog::new(file, path.clone());
        log.cap = cap;
        (SystemRunner::new(false).with_log(Some(log)), path)
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[cfg(unix)]
    #[test]
    fn steps_are_logged_in_order_with_their_own_error_tail() {
        let dir = tempfile::tempdir().unwrap();
        let (mut r, path) = log_runner(dir.path(), LOG_CAP);
        assert_eq!(
            r.run(&sh("echo first; echo oops >&2; echo second")),
            StepResult::Ok
        );
        let failed = r.run(&sh("echo a; echo b >&2; exit 3"));
        let StepResult::Failed(why) = failed else {
            panic!("{failed:?}")
        };
        assert!(why.starts_with("exited with exit status: 3"), "{why}");
        assert!(why.ends_with(": a\nb"), "only this step's output: {why}");
        let log = std::fs::read_to_string(&path).unwrap();
        let first = log.find("first").unwrap();
        assert!(
            first < log.find("oops").unwrap()
                && log.find("oops").unwrap() < log.find("second").unwrap()
        );
        assert_eq!(log.matches("\n== sh -c ").count(), 2, "{log}");
    }

    #[cfg(unix)]
    #[test]
    fn the_log_stops_at_its_cap_and_steps_still_run() {
        let dir = tempfile::tempdir().unwrap();
        let (mut r, path) = log_runner(dir.path(), 1024 * 1024);
        assert_eq!(
            r.run(&sh("head -c 1100000 /dev/zero | tr '\\0' x")),
            StepResult::Ok
        );
        assert_eq!(r.run(&sh("echo after-cap")), StepResult::Ok);
        let StepResult::Failed(why) = r.run(&sh("echo gone; echo late-error >&2; exit 1")) else {
            panic!("should fail")
        };
        assert!(why.contains("late-error"), "falls back to stderr: {why}");
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.contains("log truncated at 1 MiB"));
        assert!(!log.contains("after-cap"));
    }

    #[cfg(unix)]
    #[test]
    fn verbose_steps_are_noted_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let (r, path) = log_runner(dir.path(), LOG_CAP);
        let mut r = SystemRunner { verbose: true, ..r };
        assert_eq!(r.run(&["true".to_string()]), StepResult::Ok);
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.contains("== true"));
        assert!(log.contains("not logged"));
    }

    #[test]
    fn old_reports_still_load() {
        let json = r#"{"name":"apt","group":"updates","steps":[]}"#;
        let r: Report = serde_json::from_str(json).unwrap();
        assert_eq!(r.changes, None);
    }
}
