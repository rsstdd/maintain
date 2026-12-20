//! Optional user config at `$XDG_CONFIG_HOME/maintain/config.toml`
//! (default `~/.config/maintain/config.toml`, on macOS too).
//!
//! ```toml
//! notify = "failure"          # always | failure | never
//! disk_warn_percent = 85
//! stale_after_days = 14
//! docker_volume_warn = 50   # warn at this many unused anonymous Docker volumes
//! history_keep = 50
//! release_age_days = 3      # dev tools skip releases younger than this (0: off)
//! npm_ignore_scripts = true # npm global updates run no install scripts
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
//! [managers.uv-cache]
//! steps = [["cache", "clean"]]   # tasks that run as root can't be changed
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
    pub release_age_days: Option<u32>,
    pub npm_ignore_scripts: Option<bool>,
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

/// Why the config at `path` can't be trusted: another user owns it or its
/// folder, or someone else can write to either.
#[cfg(unix)]
fn permission_problem(path: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let me: u32 = crate::sys::uid()?.parse().ok()?;
    let file = std::fs::metadata(path).ok()?;
    if let Some(why) = perm_reason(file.uid(), file.mode(), me, false) {
        return Some(format!("{} {why}", path.display()));
    }
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty())?;
    let d = std::fs::metadata(dir).ok()?;
    perm_reason(d.uid(), d.mode(), me, true).map(|why| format!("{} {why}", dir.display()))
}

#[cfg(not(unix))]
fn permission_problem(_: &Path) -> Option<String> {
    None
}

/// Files must be yours; folders yours or root's. Neither may be writable by
/// group or others, except a sticky folder like `/tmp`, where others can't
/// replace your file.
fn perm_reason(owner: u32, mode: u32, me: u32, dir: bool) -> Option<String> {
    let sticky = dir && mode & 0o1000 != 0;
    if owner != me && !(dir && owner == 0) {
        Some(format!("is owned by uid {owner}, not you"))
    } else if mode & 0o022 != 0 && !sticky {
        Some(format!(
            "can be written by other users (mode {:o}); run `chmod go-w` on it",
            mode & 0o7777
        ))
    } else {
        None
    }
}

/// Loads `path`. A missing file is fine unless the user named it explicitly.
pub fn load(path: &Path, explicit: bool) -> Result<Config, String> {
    if let Some(why) = permission_problem(path) {
        return Err(format!("refusing to use the config: {why}"));
    }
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

    /// Dev tools skip releases younger than this; 0 turns it off.
    pub fn release_age_days(&self) -> u32 {
        self.release_age_days.unwrap_or(3)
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
                // apt-get, snap and the like take options that run arbitrary
                // commands, so steps that run as root stay as built.
                if m.sudo {
                    return Err(format!(
                        "config: can't change the steps of {name}, which runs as root"
                    ));
                }
                m.steps = steps.clone();
                m.dynamic = None;
            }
        }

        if self.npm_ignore_scripts == Some(false) {
            for m in managers.iter_mut().filter(|m| m.name == "npm-global") {
                for step in &mut m.steps {
                    step.retain(|a| a != "--ignore-scripts");
                }
            }
        }

        for c in &self.custom {
            if c.sudo {
                return Err(format!(
                    "config: custom task '{}' can't use sudo; only built-in tasks run as root",
                    c.name
                ));
            }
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
                delay: None,
                check: None,
                inventory: None,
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
            enabled = false
            [managers.uv-cache]
            steps = [["cache", "clean"]]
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
        assert!(
            !get(&ms, "apt").default_enabled,
            "sudo tasks can still be turned off"
        );
        assert_eq!(get(&ms, "uv-cache").steps, [["cache", "clean"]]);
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
        let cfg = parse("[managers.docker-prune]\nsteps = [[\"image\", \"prune\"]]").unwrap();
        let mut ms = ubuntu();
        cfg.apply(&mut ms).unwrap();
        assert!(get(&ms, "docker-prune").dynamic.is_none());
    }

    #[test]
    fn config_cannot_widen_root() {
        for name in ["apt", "snap-revisions", "journal", "fstrim"] {
            let cfg = parse(&format!("[managers.{name}]\nsteps = [[\"x\"]]")).unwrap();
            let err = cfg.apply(&mut ubuntu()).unwrap_err();
            assert!(err.contains("runs as root"), "{name}: {err}");
        }
        let cfg =
            parse("[[custom]]\nname = \"x\"\nprogram = \"x\"\nsudo = true\nsteps = []").unwrap();
        assert!(
            cfg.apply(&mut ubuntu())
                .unwrap_err()
                .contains("can't use sudo")
        );
    }

    #[test]
    fn config_permissions() {
        assert_eq!(perm_reason(1000, 0o100644, 1000, false), None);
        assert_eq!(perm_reason(1000, 0o40755, 1000, true), None);
        assert_eq!(perm_reason(0, 0o41777, 1000, true), None, "sticky /tmp");
        assert!(
            perm_reason(0, 0o100644, 1000, false)
                .unwrap()
                .contains("uid 0")
        );
        assert!(
            perm_reason(1000, 0o100666, 1000, false)
                .unwrap()
                .contains("666")
        );
        assert!(perm_reason(1000, 0o40775, 1000, true).is_some());
        assert!(perm_reason(1001, 0o40755, 1000, true).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn load_refuses_writable_config() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "notify = \"never\"").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load(&p, true).is_ok());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(load(&p, true).unwrap_err().contains("refusing"));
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

    #[test]
    fn supply_chain_settings() {
        assert_eq!(parse("").unwrap().release_age_days(), 3);
        assert_eq!(parse("release_age_days = 0").unwrap().release_age_days(), 0);
        let npm = |cfg: &str| {
            let mut ms = ubuntu();
            parse(cfg).unwrap().apply(&mut ms).unwrap();
            get(&ms, "npm-global").steps[0].clone()
        };
        assert!(npm("").contains(&"--ignore-scripts".to_string()));
        assert!(!npm("npm_ignore_scripts = false").contains(&"--ignore-scripts".to_string()));
    }
}
