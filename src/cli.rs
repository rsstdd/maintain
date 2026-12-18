//! Command-line flags and manager selection.

use std::path::PathBuf;

use clap::Parser;

use crate::managers::{ALL_NAMES, Manager};

#[derive(Debug, Parser)]
#[command(version, about)]
pub struct Cli {
    /// Print the commands that would run, without running them
    #[arg(long)]
    pub dry_run: bool,

    /// List package managers for this machine and whether they were found
    #[arg(long)]
    pub list: bool,

    /// Stream each command's output live
    #[arg(short, long)]
    pub verbose: bool,

    /// Run only these managers (comma-separated); also enables opt-in ones like winget
    #[arg(long, value_delimiter = ',', value_name = "NAMES")]
    pub only: Vec<String>,

    /// Don't run these managers (comma-separated)
    #[arg(long, value_delimiter = ',', value_name = "NAMES")]
    pub skip: Vec<String>,

    /// Config file [default: $XDG_CONFIG_HOME/maintain/config.toml or ~/.config/maintain/config.toml]
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
}

/// Picks the managers to run. Names valid on any platform are accepted, so the
/// same flags work on every machine; names that are never valid are an error.
pub fn select(all: &[Manager], only: &[String], skip: &[String]) -> Result<Vec<Manager>, String> {
    for name in only.iter().chain(skip) {
        let known = ALL_NAMES.contains(&name.as_str()) || all.iter().any(|m| &m.name == name);
        if !known {
            let mut valid: Vec<&str> = ALL_NAMES.to_vec();
            valid.extend(all.iter().map(|m| m.name.as_str()));
            valid.sort_unstable();
            valid.dedup();
            return Err(format!(
                "unknown manager '{name}' (valid: {})",
                valid.join(", ")
            ));
        }
    }

    Ok(all
        .iter()
        .filter(|m| {
            if only.is_empty() {
                m.default_enabled
            } else {
                only.contains(&m.name)
            }
        })
        .filter(|m| !skip.contains(&m.name))
        .cloned()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managers::builtin;
    use crate::platform::{Os, Platform, parse_os_release};

    fn ubuntu_wsl() -> Vec<Manager> {
        builtin(&Platform {
            os: Os::Linux,
            distro: Some(parse_os_release("ID=ubuntu")),
            wsl: true,
        })
    }

    fn names(ms: &[Manager]) -> Vec<&str> {
        ms.iter().map(|m| m.name.as_str()).collect()
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn default_excludes_opt_in() {
        let sel = select(&ubuntu_wsl(), &[], &[]).unwrap();
        assert!(!names(&sel).contains(&"winget"));
        assert!(names(&sel).contains(&"apt"));
    }

    #[test]
    fn only_enables_opt_in() {
        let sel = select(&ubuntu_wsl(), &s(&["winget"]), &[]).unwrap();
        assert_eq!(names(&sel), ["winget"]);
    }

    #[test]
    fn skip() {
        let sel = select(&ubuntu_wsl(), &[], &s(&["apt", "mas"])).unwrap();
        assert!(!names(&sel).contains(&"apt"));
    }

    #[test]
    fn unknown_name_errors() {
        let err = select(&ubuntu_wsl(), &s(&["yum"]), &[]).unwrap_err();
        assert!(err.contains("yum") && err.contains("apt"));
    }

    #[test]
    fn parses_comma_lists() {
        let cli =
            Cli::try_parse_from(["maintain", "--only", "apt,snap", "--skip=brew", "-v"]).unwrap();
        assert_eq!(cli.only, ["apt", "snap"]);
        assert_eq!(cli.skip, ["brew"]);
        assert!(cli.verbose);
    }
}
