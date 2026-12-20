//! Command-line interface and task selection.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::managers::{ALL_NAMES, Group, Manager};
use crate::schedule::Frequency;

#[derive(Debug, Parser)]
#[command(version, about, args_conflicts_with_subcommands = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Cmd>,

    #[command(flatten)]
    pub run: RunArgs,

    /// Config file [default: $XDG_CONFIG_HOME/maintain/config.toml or ~/.config/maintain/config.toml]
    #[arg(long, value_name = "PATH", global = true)]
    pub config: Option<PathBuf>,
}

#[derive(Debug, Default, Args)]
pub struct RunArgs {
    /// Print the commands that would run, without running them
    #[arg(long)]
    pub dry_run: bool,

    /// List tasks for this machine and whether they were found
    #[arg(long)]
    pub list: bool,

    /// Stream each command's output live
    #[arg(short, long)]
    pub verbose: bool,

    /// Run only these tasks or groups (comma-separated); also enables opt-in ones
    #[arg(long, value_delimiter = ',', value_name = "NAMES")]
    pub only: Vec<String>,

    /// Also run these opt-in tasks or groups, e.g. `--with windows,nix`
    #[arg(long, value_delimiter = ',', value_name = "NAMES")]
    pub with: Vec<String>,

    /// Don't run these tasks or groups (comma-separated)
    #[arg(long, value_delimiter = ',', value_name = "NAMES")]
    pub skip: Vec<String>,

    /// Never prompt: sudo steps run only if sudoers allows them (see `maintain sudoers`)
    #[arg(long)]
    pub unattended: bool,

    /// Print the run record as JSON on stdout
    #[arg(long)]
    pub json: bool,

    /// Don't send a desktop notification
    #[arg(long)]
    pub no_notify: bool,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Run the health checks only
    Doctor {
        /// Print findings as JSON
        #[arg(long)]
        json: bool,
        /// Send a desktop notification with the result
        #[arg(long)]
        notify: bool,
    },
    /// Show the most recent run
    Last {
        /// Print the run record as JSON
        #[arg(long)]
        json: bool,
        /// Print the run's full command output instead
        #[arg(long, conflicts_with = "json")]
        log: bool,
    },
    /// List the packages runs installed, updated or removed
    Changes {
        /// How far back to look, in days
        #[arg(long, default_value = "7d", value_name = "DAYS")]
        since: String,
        /// Only packages whose name contains this
        #[arg(long, value_name = "NAME")]
        package: Option<String>,
        /// Print the changes as JSON
        #[arg(long)]
        json: bool,
    },
    /// List recent runs
    History {
        /// How many runs to show
        #[arg(short, default_value_t = 10)]
        n: usize,
    },
    /// Run maintain automatically (systemd timer, launchd, or Windows Task Scheduler)
    Schedule {
        #[command(subcommand)]
        action: ScheduleCmd,
    },
    /// Let scheduled runs use sudo for exactly the commands maintain runs
    Sudoers {
        #[command(subcommand)]
        action: SudoersCmd,
    },
}

#[derive(Debug, Subcommand)]
pub enum ScheduleCmd {
    /// Install or replace the schedule
    Install {
        /// How often to run [default: config `schedule.frequency`, else weekly]
        #[arg(long, value_enum)]
        every: Option<Frequency>,
        /// Print the files/commands instead of installing
        #[arg(long)]
        print: bool,
    },
    /// Remove the schedule
    Remove,
    /// Check the schedule: scheduler state, next and last run, drift and the latest run
    ///
    /// Drift means the schedule runs a different executable or PATH than this
    /// invocation, or a different frequency than `schedule.frequency` in the
    /// config (only when that's set). Exits 0 when healthy; 1 when the schedule
    /// is missing, disabled or drifted, or the latest maintain run failed; 2
    /// when the scheduler can't be queried.
    Status,
}

#[derive(Debug, Subcommand)]
pub enum SudoersCmd {
    /// Print the rule that `install` would write
    Print,
    /// Validate with visudo and install to /etc/sudoers.d/maintain
    Install,
    /// Remove /etc/sudoers.d/maintain
    Remove,
}

/// Expands task and group names. Names valid on any platform are accepted, so the
/// same flags work on every machine; names that are never valid are an error.
fn expand<'a>(all: &'a [Manager], names: &[String]) -> Result<Vec<&'a str>, String> {
    let mut out = Vec::new();
    for name in names {
        if let Some(g) = Group::parse(name) {
            out.extend(all.iter().filter(|m| m.group == g).map(|m| m.name.as_str()));
        } else if let Some(m) = all.iter().find(|m| &m.name == name) {
            out.push(m.name.as_str());
        } else if !ALL_NAMES.contains(&name.as_str()) {
            let mut valid: Vec<&str> = Group::ALL.iter().map(|g| g.name()).collect();
            valid.extend(ALL_NAMES);
            valid.extend(all.iter().map(|m| m.name.as_str()));
            valid.sort_unstable();
            valid.dedup();
            return Err(format!(
                "unknown task or group '{name}' (valid: {})",
                valid.join(", ")
            ));
        }
    }
    Ok(out)
}

/// Picks the tasks to run, in their normal order.
pub fn select(all: &[Manager], args: &RunArgs) -> Result<Vec<Manager>, String> {
    let only = expand(all, &args.only)?;
    let with = expand(all, &args.with)?;
    let skip = expand(all, &args.skip)?;
    Ok(all
        .iter()
        .filter(|m| {
            let n = m.name.as_str();
            let base = if args.only.is_empty() {
                m.default_enabled || with.contains(&n)
            } else {
                only.contains(&n)
            };
            base && !skip.contains(&n)
        })
        .cloned()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managers::builtin;
    use crate::platform::Platform;

    fn ubuntu_wsl() -> Vec<Manager> {
        builtin(&Platform::test_linux("ID=ubuntu", true))
    }

    fn names(ms: &[Manager]) -> Vec<&str> {
        ms.iter().map(|m| m.name.as_str()).collect()
    }

    fn args(only: &[&str], with: &[&str], skip: &[&str]) -> RunArgs {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect();
        RunArgs {
            only: s(only),
            with: s(with),
            skip: s(skip),
            ..Default::default()
        }
    }

    #[test]
    fn default_excludes_opt_in() {
        let sel = names(&select(&ubuntu_wsl(), &args(&[], &[], &[])).unwrap()).join(",");
        assert!(sel.contains("apt") && sel.contains("docker-prune") && sel.contains("rustup"));
        assert!(!sel.contains("winget") && !sel.contains("nix"));
    }

    #[test]
    fn only_tasks_and_groups() {
        let all = ubuntu_wsl();
        assert_eq!(
            names(&select(&all, &args(&["winget"], &[], &[])).unwrap()),
            ["winget"]
        );
        let windows = select(&all, &args(&["windows"], &[], &[])).unwrap();
        assert_eq!(
            names(&windows),
            [
                "winget",
                "wsl-update",
                "store-apps",
                "defender-signatures",
                "defender-scan",
                "windows-temp"
            ]
        );
        let cleanup = select(&all, &args(&["cleanup"], &[], &["docker-prune"])).unwrap();
        assert!(cleanup.iter().all(|m| m.group == Group::Cleanup));
        assert!(!names(&cleanup).contains(&"docker-prune"));
    }

    #[test]
    fn with_adds_to_defaults() {
        let sel = names(&select(&ubuntu_wsl(), &args(&[], &["windows", "nix"], &["dev"])).unwrap())
            .join(",");
        assert!(sel.contains("apt") && sel.contains("winget") && sel.contains("wsl-update"));
        assert!(!sel.contains("nix") && !sel.contains("rustup")); // skip wins
    }

    #[test]
    fn names_from_other_platforms_are_accepted() {
        assert!(select(&ubuntu_wsl(), &args(&[], &[], &["mas"])).is_ok());
    }

    #[test]
    fn unknown_name_errors() {
        let err = select(&ubuntu_wsl(), &args(&["yum"], &[], &[])).unwrap_err();
        assert!(err.contains("yum") && err.contains("cleanup") && err.contains("apt"));
    }

    #[test]
    fn parses_flags_and_subcommands() {
        let cli =
            Cli::try_parse_from(["maintain", "--only", "apt,snap", "--skip=brew", "-v"]).unwrap();
        assert_eq!(cli.run.only, ["apt", "snap"]);
        assert!(cli.run.verbose && cli.command.is_none());

        let cli = Cli::try_parse_from([
            "maintain", "schedule", "install", "--every", "daily", "--config", "/c.toml",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Cmd::Schedule {
                action: ScheduleCmd::Install {
                    every: Some(Frequency::Daily),
                    print: false
                }
            })
        ));
        assert_eq!(cli.config, Some(PathBuf::from("/c.toml")));

        assert!(Cli::try_parse_from(["maintain", "--dry-run", "doctor"]).is_err());
    }
}
