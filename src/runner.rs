//! Runs a manager's steps and reports the results.

use std::path::Path;
use std::process::{Command, Stdio};

use indicatif::ProgressBar;

use crate::managers::Manager;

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
/// asked for once up front, so a step never stops to prompt mid-run.
pub fn build_argv(m: &Manager, program: &Path, args: &[String], root: bool) -> Vec<String> {
    let mut argv = Vec::with_capacity(args.len() + 3);
    if m.sudo && !root {
        argv.push("sudo".into());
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
                let tail: Vec<&str> = stderr.trim().lines().rev().take(5).collect();
                let tail: Vec<&str> = tail.into_iter().rev().collect();
                StepResult::Failed(format!("exited with {}: {}", out.status, tail.join("\n")))
            }
            Err(e) => StepResult::Failed(format!("failed to start: {e}")),
        }
    }
}

/// Prints each command instead of running it.
pub struct DryRun;

impl Runner for DryRun {
    fn run(&mut self, argv: &[String]) -> StepResult {
        println!("  {}", display(argv));
        StepResult::Ok
    }
}

pub enum Event<'a> {
    Start(&'a str),
    Done(&'a str, &'a StepResult),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub name: String,
    pub ok: usize,
    pub failed: usize,
    /// Set when the manager was selected and found but could not run at all.
    pub skipped: Option<String>,
}

impl Report {
    pub fn skipped(name: &str, reason: &str) -> Self {
        Self {
            name: name.into(),
            ok: 0,
            failed: 0,
            skipped: Some(reason.into()),
        }
    }
}

/// Runs every step of `m`, continuing past failures.
pub fn run_manager(
    m: &Manager,
    program: &Path,
    root: bool,
    runner: &mut dyn Runner,
    mut on_event: impl FnMut(Event),
) -> Report {
    let mut report = Report {
        name: m.name.clone(),
        ok: 0,
        failed: 0,
        skipped: None,
    };
    for args in &m.steps {
        let label = format!("{} {}", m.name, args.join(" "));
        on_event(Event::Start(&label));
        let result = runner.run(&build_argv(m, program, args, root));
        match result {
            StepResult::Ok => report.ok += 1,
            StepResult::Failed(_) => report.failed += 1,
        }
        on_event(Event::Done(&label, &result));
    }
    report
}

/// 0 if everything ran cleanly, 1 if any step failed or a manager was skipped.
pub fn exit_code(reports: &[Report]) -> u8 {
    if reports.iter().any(|r| r.failed > 0 || r.skipped.is_some()) {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Recorder {
        calls: Vec<Vec<String>>,
        fail_on: Option<usize>,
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
        Manager {
            name: "apt".into(),
            program: "apt-get".into(),
            sudo: true,
            default_enabled: true,
            windows_side: false,
            steps: vec![
                vec!["update".into()],
                vec!["upgrade".into(), "-y".into()],
                vec!["autoclean".into()],
            ],
        }
    }

    #[test]
    fn sudo_prefix_and_order() {
        let mut r = Recorder::default();
        let report = run_manager(&apt(), Path::new("/usr/bin/apt-get"), false, &mut r, |_| {});
        assert_eq!(r.calls[0], ["sudo", "-n", "/usr/bin/apt-get", "update"]);
        assert_eq!(
            r.calls[1],
            ["sudo", "-n", "/usr/bin/apt-get", "upgrade", "-y"]
        );
        assert_eq!(r.calls.len(), 3);
        assert_eq!((report.ok, report.failed), (3, 0));
    }

    #[test]
    fn root_skips_sudo() {
        let mut r = Recorder::default();
        run_manager(&apt(), Path::new("/usr/bin/apt-get"), true, &mut r, |_| {});
        assert_eq!(r.calls[0], ["/usr/bin/apt-get", "update"]);
    }

    #[test]
    fn failure_continues_and_sets_exit_code() {
        let mut r = Recorder {
            fail_on: Some(0),
            ..Default::default()
        };
        let mut done = 0;
        let report = run_manager(&apt(), Path::new("apt-get"), true, &mut r, |e| {
            if let Event::Done(..) = e {
                done += 1;
            }
        });
        assert_eq!((report.ok, report.failed, done), (2, 1, 3));
        assert_eq!(exit_code(std::slice::from_ref(&report)), 1);
        assert_eq!(
            exit_code(&[Report {
                failed: 0,
                ..report
            }]),
            0
        );
        assert_eq!(exit_code(&[Report::skipped("apt", "sudo")]), 1);
    }

    #[test]
    fn display_quotes() {
        let argv: Vec<String> = ["/mnt/c/Program Files/x.exe", "a", "it's"]
            .map(String::from)
            .to_vec();
        assert_eq!(display(&argv), r"'/mnt/c/Program Files/x.exe' a 'it'\''s'");
    }
}
