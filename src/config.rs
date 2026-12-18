//! Optional user config at `$XDG_CONFIG_HOME/maintain/config.toml`
//! (default `~/.config/maintain/config.toml`, on macOS too).
//!
//! ```toml
//! notify = "failure"          # always | failure | never
//! disk_warn_percent = 85
//! stale_after_days = 14
//! docker_volume_warn = 50   # warn at this many unused anonymous Docker volumes
//! history_keep = 50
//!
//! [schedule]
//! frequency = "weekly"        # daily | weekly | monthly
//!
//! [managers.brew]
//! enabled = false
//!
//! [managers.winget]
//! enabled = true              # opt in to the Windows side on WSL
//!
//! [managers.apt]
//! steps = [["update"], ["full-upgrade", "-y"]]
//!
//! [[custom]]
//! name = "tldr"
//! program = "tldr"
//! group = "dev"
//! steps = [["--update"]]
//! ```

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::managers::{ALL_NAMES, Group, Manager};
use crate::notify;
use crate::schedule::Frequency;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub notify: Option<notify::Mode>,
    pub disk_warn_percent: Option<u8>,
    pub stale_after_days: Option<u32>,
    pub docker_volume_warn: Option<usize>,
    pub history_keep: Option<usize>,
    #[serde(default)]
    pub schedule: ScheduleConfig,
    #[serde(default)]
    pub managers: BTreeMap<String, Override>,
    #[serde(default)]
    pub custom: Vec<Custom>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleConfig {
    pub frequency: Option<Frequency>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Override {
    pub enabled: Option<bool>,
    pub steps: Option<Vec<Vec<String>>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Custom {
    pub name: String,
    pub program: String,
    #[serde(default)]
    pub sudo: bool,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub windows_side: bool,
    #[serde(default = "updates")]
    pub group: Group,
    pub steps: Vec<Vec<String>>,
}

fn yes() -> bool {
    true
}

fn updates() -> Group {
    Group::Updates
}

pub fn default_path() -> Option<PathBuf> {
    path_from(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
    )
}

fn path_from(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let base = match xdg.map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => PathBuf::from(home?).join(".config"),
    };
    Some(base.join("maintain").join("config.toml"))
}

/// Loads `path`. A missing file is fine unless the user named it explicitly.
pub fn load(path: &Path, explicit: bool) -> Result<Config, String> {
    match std::fs::read_to_string(path) {
        Ok(s) => parse(&s).map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !explicit => Ok(Config::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

pub fn parse(s: &str) -> Result<Config, toml::de::Error> {
    toml::from_str(s)
}

impl Config {
    pub fn disk_warn_percent(&self) -> u8 {
        self.disk_warn_percent.unwrap_or(85).clamp(1, 100)
    }

    pub fn stale_after_days(&self) -> u32 {
        self.stale_after_days.unwrap_or(14)
    }

    pub fn docker_volume_warn(&self) -> usize {
        self.docker_volume_warn.unwrap_or(50).max(1)
    }

    pub fn history_keep(&self) -> usize {
        self.history_keep.unwrap_or(50).max(1)
    }

    /// Applies overrides and appends custom tasks.
    /// Overrides for a known task that doesn't exist on this platform are ignored.
    pub fn apply(&self, managers: &mut Vec<Manager>) -> Result<(), String> {
        for (name, ov) in &self.managers {
            if !ALL_NAMES.contains(&name.as_str()) {
                return Err(format!(
                    "config: unknown task [managers.{name}] (known: {})",
                    ALL_NAMES.join(", ")
                ));
            }
            let Some(m) = managers.iter_mut().find(|m| &m.name == name) else {
                continue;
            };
            if let Some(enabled) = ov.enabled {
                m.default_enabled = enabled;
            }
            if let Some(steps) = &ov.steps {
                m.steps = steps.clone();
                m.dynamic = None;
            }
        }

        for c in &self.custom {
            if ALL_NAMES.contains(&c.name.as_str())
                || Group::parse(&c.name).is_some()
                || managers.iter().any(|m| m.name == c.name)
            {
                return Err(format!(
                    "config: custom task '{}' clashes with an existing name",
                    c.name
                ));
            }
            managers.push(Manager {
                name: c.name.clone(),
                program: c.program.clone(),
                sudo: c.sudo,
                default_enabled: c.enabled,
                windows_side: c.windows_side,
                fixed: None,
                group: c.group,
                dynamic: None,
                steps: c.steps.clone(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managers::builtin;
    use crate::platform::Platform;

    fn ubuntu() -> Vec<Manager> {
        builtin(&Platform::test_linux("ID=ubuntu", true))
    }

    fn get<'a>(ms: &'a [Manager], name: &str) -> &'a Manager {
        ms.iter().find(|m| m.name == name).unwrap()
    }

    #[test]
    fn overrides_and_custom() {
        let cfg = parse(
            r#"
            [managers.brew]
            enabled = false
            [managers.winget]
            enabled = true
            [managers.apt]
            steps = [["update"], ["full-upgrade", "-y"]]
            [managers.mas]            # macOS-only: ignored on Linux
            enabled = false
            [[custom]]
            name = "tldr"
            program = "tldr"
            group = "dev"
            steps = [["--update"]]
            "#,
        )
        .unwrap();
        let mut ms = ubuntu();
        cfg.apply(&mut ms).unwrap();

        assert!(!get(&ms, "brew").default_enabled);
        assert!(get(&ms, "winget").default_enabled);
        assert_eq!(get(&ms, "apt").steps.len(), 2);
        let t = get(&ms, "tldr");
        assert!(t.default_enabled && !t.sudo && t.group == Group::Dev);
    }

    #[test]
    fn settings() {
        let cfg = parse(
            "notify = \"always\"\ndisk_warn_percent = 90\nhistory_keep = 0\n[schedule]\nfrequency = \"daily\"",
        )
        .unwrap();
        assert_eq!(cfg.notify, Some(notify::Mode::Always));
        assert_eq!(cfg.disk_warn_percent(), 90);
        assert_eq!(cfg.stale_after_days(), 14);
        assert_eq!(cfg.docker_volume_warn(), 50);
        assert_eq!(cfg.history_keep(), 1);
        assert_eq!(cfg.schedule.frequency, Some(Frequency::Daily));
        assert!(parse("notify = \"sometimes\"").is_err());
    }

    #[test]
    fn steps_override_disables_dynamic() {
        let cfg = parse("[managers.snap-revisions]\nsteps = [[\"list\"]]").unwrap();
        let mut ms = ubuntu();
        cfg.apply(&mut ms).unwrap();
        assert!(get(&ms, "snap-revisions").dynamic.is_none());
    }

    #[test]
    fn unknown_task_is_an_error() {
        let cfg = parse("[managers.yum]\nenabled = true").unwrap();
        assert!(cfg.apply(&mut ubuntu()).unwrap_err().contains("yum"));
    }

    #[test]
    fn custom_name_clash_is_an_error() {
        for name in ["apt", "cleanup"] {
            let cfg = parse(&format!(
                "[[custom]]\nname = \"{name}\"\nprogram = \"x\"\nsteps = []"
            ))
            .unwrap();
            assert!(cfg.apply(&mut ubuntu()).is_err(), "{name}");
        }
    }

    #[test]
    fn bad_toml_and_unknown_keys_fail() {
        assert!(parse("[managers.apt\n").is_err());
        assert!(parse("[managers.apt]\nenable = true").is_err());
        assert!(parse("colour = true").is_err());
    }

    #[test]
    fn load_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("nope.toml");
        assert!(load(&p, false).unwrap().managers.is_empty());
        assert!(load(&p, true).is_err());
    }

    #[test]
    fn config_path() {
        assert_eq!(
            path_from(Some("/x".into()), Some("/home/u".into())).unwrap(),
            PathBuf::from("/x/maintain/config.toml")
        );
        assert_eq!(
            path_from(Some("relative".into()), Some("/home/u".into())).unwrap(),
            PathBuf::from("/home/u/.config/maintain/config.toml")
        );
        assert_eq!(path_from(None, None), None);
    }
}
