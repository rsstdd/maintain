//! Optional user config at `$XDG_CONFIG_HOME/maintain/config.toml`
//! (default `~/.config/maintain/config.toml`, on macOS too).
//!
//! ```toml
//! [managers.brew]
//! enabled = false
//!
//! [managers.winget]
//! enabled = true          # opt in to the Windows side on WSL
//!
//! [managers.apt]
//! steps = [["update"], ["full-upgrade", "-y"]]
//!
//! [[custom]]
//! name = "npm"
//! program = "npm"
//! steps = [["update", "-g"]]
//! ```

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::managers::{ALL_NAMES, Manager};

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub managers: BTreeMap<String, Override>,
    #[serde(default)]
    pub custom: Vec<Custom>,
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
    pub steps: Vec<Vec<String>>,
}

fn yes() -> bool {
    true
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
    /// Applies overrides and appends custom managers.
    /// Overrides for a known manager that doesn't exist on this platform are ignored.
    pub fn apply(&self, managers: &mut Vec<Manager>) -> Result<(), String> {
        for (name, ov) in &self.managers {
            if !ALL_NAMES.contains(&name.as_str()) {
                return Err(format!(
                    "config: unknown manager [managers.{name}] (known: {})",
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
            }
        }

        for c in &self.custom {
            if ALL_NAMES.contains(&c.name.as_str()) || managers.iter().any(|m| m.name == c.name) {
                return Err(format!(
                    "config: custom manager '{}' clashes with an existing name",
                    c.name
                ));
            }
            managers.push(Manager {
                name: c.name.clone(),
                program: c.program.clone(),
                sudo: c.sudo,
                default_enabled: c.enabled,
                windows_side: c.windows_side,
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
    use crate::platform::{Os, Platform, parse_os_release};

    fn ubuntu() -> Vec<Manager> {
        builtin(&Platform {
            os: Os::Linux,
            distro: Some(parse_os_release("ID=ubuntu")),
            wsl: true,
        })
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
            name = "npm"
            program = "npm"
            steps = [["update", "-g"]]
            "#,
        )
        .unwrap();
        let mut ms = ubuntu();
        cfg.apply(&mut ms).unwrap();

        assert!(!get(&ms, "brew").default_enabled);
        assert!(get(&ms, "winget").default_enabled);
        assert_eq!(get(&ms, "apt").steps.len(), 2);
        let npm = get(&ms, "npm");
        assert!(npm.default_enabled && !npm.sudo);
        assert_eq!(npm.steps, [["update", "-g"]]);
    }

    #[test]
    fn unknown_manager_is_an_error() {
        let cfg = parse("[managers.yum]\nenabled = true").unwrap();
        assert!(cfg.apply(&mut ubuntu()).unwrap_err().contains("yum"));
    }

    #[test]
    fn custom_name_clash_is_an_error() {
        let cfg = parse("[[custom]]\nname = \"apt\"\nprogram = \"x\"\nsteps = []").unwrap();
        assert!(cfg.apply(&mut ubuntu()).is_err());
    }

    #[test]
    fn bad_toml_and_unknown_keys_fail() {
        assert!(parse("[managers.apt\n").is_err());
        assert!(parse("[managers.apt]\nenable = true").is_err());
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
