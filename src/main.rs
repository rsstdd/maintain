use std::process::{Command, Stdio};

use env_logger::Env;
use indicatif::{ProgressBar, ProgressStyle};
use log::{error, info, warn};

const BREW_COMMANDS: &[&[&str]] = &[
    &["update"],
    &["upgrade"],
    &["upgrade", "--cask"],
    &["missing"],
    &["cleanup"],
    &["autoremove"],
    &["doctor"],
];

const APT_COMMANDS: &[&[&str]] = &[
    &["update"],
    &["upgrade", "-y"],
    &["dist-upgrade", "-y"],
    &["autoremove", "-y"],
    &["autoclean"],
];

/// Returns true if `program` can be spawned (i.e. it is on PATH).
fn is_installed(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
        .unwrap_or(false)
}

/// Runs each command in `commands` with `program`, optionally prefixed by `sudo`.
/// Failures are logged and the remaining steps still run.
fn run_steps(program: &str, commands: &[&[&str]], sudo: bool, style: &ProgressStyle) {
    if !is_installed(program) {
        warn!("{program} not found on PATH, skipping");
        return;
    }

    info!("Running {program}...");
    let pb = ProgressBar::new(commands.len() as u64);
    pb.set_style(style.clone());

    for args in commands {
        let label = format!("{program} {}", args.join(" "));
        pb.set_message(label.clone());

        let mut cmd = if sudo {
            let mut c = Command::new("sudo");
            c.arg(program);
            c
        } else {
            Command::new(program)
        };
        cmd.args(*args);

        // Suspend the bar so sudo prompts and command output aren't clobbered.
        let result = pb.suspend(|| cmd.stderr(Stdio::piped()).output());

        match result {
            Ok(out) if out.status.success() => pb.println(format!("[+] {label}")),
            Ok(out) => {
                pb.println(format!("[!] {label}"));
                error!(
                    "{label} exited with {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Err(e) => {
                pb.println(format!("[!] {label}"));
                error!("{label} failed to start: {e}");
            }
        }
        pb.inc(1);
    }

    pb.finish_with_message(format!("{program} done"));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::init_from_env(
        Env::default()
            .filter_or("MY_LOG_LEVEL", "info")
            .write_style_or("MY_LOG_STYLE", "always"),
    );

    let style = ProgressStyle::with_template(
        "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] ({pos}/{len}) {msg}",
    )?
    .progress_chars("=> ");

    run_steps("brew", BREW_COMMANDS, false, &style);
    run_steps("apt-get", APT_COMMANDS, !is_root(), &style);

    Ok(())
}
