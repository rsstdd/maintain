//! Runs a task's steps and records the results.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use indicatif::ProgressBar;
use serde::{Deserialize, Serialize};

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

pub struct SystemRunner {
    pub verbose: bool,
    bar: Option<ProgressBar>,
}

impl SystemRunner {
    pub fn new(verbose: bool) -> Self {
        Self { verbose, bar: None }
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

        match cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(out) if out.status.success() => StepResult::Ok,
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let lines: Vec<&str> = stderr.trim().lines().collect();
                let tail = lines[lines.len().saturating_sub(5)..].join("\n");
                StepResult::Failed(if tail.is_empty() {
                    format!("exited with {}", out.status)
                } else {
                    format!("exited with {}: {tail}", out.status)
                })
            }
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
}

impl Report {
    pub fn skipped(name: &str, group: Group, reason: &str) -> Self {
        Self {
            name: name.into(),
            group,
            steps: Vec::new(),
            skipped: Some(reason.into()),
            deferred: false,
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
}
