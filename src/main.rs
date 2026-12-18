mod cli;
mod config;
mod locate;
mod managers;
mod platform;
mod runner;

use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use clap::Parser;
use env_logger::Env;
use indicatif::{ProgressBar, ProgressStyle};
use log::{error, info, warn};

use cli::Cli;
use managers::Manager;
use platform::Platform;
use runner::{DryRun, Event, Report, Runner, StepResult, SystemRunner};

fn main() -> ExitCode {
    let cli = Cli::parse();
    env_logger::init_from_env(
        Env::default()
            .filter_or("MY_LOG_LEVEL", "info")
            .write_style_or("MY_LOG_STYLE", "always"),
    );

    match run(&cli) {
        Ok(code) => ExitCode::from(code),
        Err(msg) => {
            error!("{msg}");
            ExitCode::from(2)
        }
    }
}

fn run(cli: &Cli) -> Result<u8, String> {
    let platform = Platform::detect();
    info!("Platform: {}", platform.describe());

    let mut all = managers::builtin(&platform);
    let (config_path, explicit) = match &cli.config {
        Some(p) => (Some(p.clone()), true),
        None => (config::default_path(), false),
    };
    if let Some(path) = config_path {
        config::load(&path, explicit)?.apply(&mut all)?;
    }

    let selected = cli::select(&all, &cli.only, &cli.skip)?;
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let locate = |m: &Manager| locate::find(&m.program, &path_var, platform.wsl, m.windows_side);

    if cli.list {
        print_list(&all, &selected, locate);
        return Ok(0);
    }

    let mut plan: Vec<(Manager, PathBuf)> = Vec::new();
    for m in selected {
        match locate(&m) {
            Some(path) => plan.push((m, path)),
            None => info!("{} not found, skipping", m.name),
        }
    }
    if plan.is_empty() {
        warn!("Nothing to run");
        return Ok(0);
    }

    let mut reports = Vec::new();
    let root = is_root();
    let _keepalive = if !cli.dry_run && !root && plan.iter().any(|(m, _)| m.sudo) {
        info!("Some steps need sudo");
        if sudo_validate() {
            Some(SudoKeepAlive::start())
        } else {
            warn!("sudo authentication failed; skipping managers that need it");
            plan.retain(|(m, _)| {
                if m.sudo {
                    reports.push(Report::skipped(&m.name, "sudo authentication failed"));
                }
                !m.sudo
            });
            None
        }
    } else {
        None
    };

    let mut runner: Box<dyn Runner> = if cli.dry_run {
        Box::new(DryRun)
    } else {
        Box::new(SystemRunner::new(cli.verbose))
    };

    let style = ProgressStyle::with_template(
        "{spinner:.green} {prefix:.bold} [{elapsed_precise}] [{bar:30.cyan/blue}] {pos}/{len} {msg}",
    )
    .map_err(|e| e.to_string())?
    .progress_chars("=> ");

    for (m, path) in &plan {
        if cli.dry_run {
            println!("{}:", m.name);
            runner::run_manager(m, path, root, runner.as_mut(), |_| {});
            continue;
        }

        let pb = ProgressBar::new(m.steps.len() as u64)
            .with_style(style.clone())
            .with_prefix(m.name.clone());
        pb.enable_steady_tick(Duration::from_millis(120));
        runner.attach(&pb);

        let report = runner::run_manager(m, path, root, runner.as_mut(), |event| match event {
            Event::Start(label) => pb.set_message(label.to_string()),
            Event::Done(label, StepResult::Ok) => {
                pb.println(format!("[+] {label}"));
                pb.inc(1);
            }
            Event::Done(label, StepResult::Failed(why)) => {
                pb.println(format!("[!] {label}"));
                pb.suspend(|| error!("{label}: {why}"));
                pb.inc(1);
            }
        });
        pb.finish_and_clear();
        reports.push(report);
    }

    if !cli.dry_run {
        print_summary(&reports);
    }
    Ok(runner::exit_code(&reports))
}

fn print_list(all: &[Manager], selected: &[Manager], locate: impl Fn(&Manager) -> Option<PathBuf>) {
    println!("{:<16}{:<10}PATH", "NAME", "RUNS");
    for m in all {
        let runs = if selected.iter().any(|s| s.name == m.name) {
            "yes"
        } else {
            "no"
        };
        let path = locate(m).map_or_else(|| "not found".into(), |p| p.display().to_string());
        println!("{:<16}{runs:<10}{path}", m.name);
    }
}

fn print_summary(reports: &[Report]) {
    println!("\nSummary");
    for r in reports {
        let status = match &r.skipped {
            Some(why) => format!("skipped ({why})"),
            None if r.failed == 0 => format!("{} ok", r.ok),
            None => format!("{} ok, {} failed", r.ok, r.failed),
        };
        println!("  {:<16}{status}", r.name);
    }
}

fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
        .unwrap_or(false)
}

/// Asks for the sudo password once, before any progress bar is drawn.
fn sudo_validate() -> bool {
    Command::new("sudo")
        .arg("-v")
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Refreshes the sudo timestamp every minute so long runs don't hit a password
/// prompt part-way through. Stops when dropped.
struct SudoKeepAlive {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SudoKeepAlive {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut ticks = 0;
            while !flag.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(1));
                ticks += 1;
                if ticks % 60 == 0 {
                    let _ = Command::new("sudo")
                        .args(["-n", "-v"])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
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
