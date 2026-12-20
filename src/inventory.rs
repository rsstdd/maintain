//! What each package manager has installed, read before and after its task,
//! so a run records which packages it added, removed or changed.
//!
//! Every listing is read-only and needs no sudo. Parsers are pure and treat
//! output they can't read as an error, never as "nothing installed".

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Package name to installed version.
pub type Packages = BTreeMap<String, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inventory {
    Dpkg,
    Rpm,
    Pacman,
    Brew,
    Snap,
    Flatpak,
    Mas,
    Rustup,
    Cargo,
    Pipx,
    Uv,
    Npm,
    Gh,
    Mise,
    Nix,
}

/// Where the listing program comes from.
enum Source {
    /// The task's own program.
    Task,
    /// A system tool, found only in root-owned directories.
    Trusted(&'static str),
    /// A program next to the task's (cargo beside cargo-install-update).
    Sibling(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pkg {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Update {
    pub name: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changes {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<Pkg>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<Pkg>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub updated: Vec<Update>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.updated.is_empty()
    }

    pub fn len(&self) -> usize {
        self.added.len() + self.removed.len() + self.updated.len()
    }

    /// "12 updated, 1 added", or "no changes".
    pub fn summary(&self) -> String {
        let parts: Vec<String> = [
            (self.updated.len(), "updated"),
            (self.added.len(), "added"),
            (self.removed.len(), "removed"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect();
        if parts.is_empty() {
            "no changes".into()
        } else {
            parts.join(", ")
        }
    }

    /// One line per change: `name from → to`, `+ name version`, `- name version`.
    pub fn lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .updated
            .iter()
            .map(|u| format!("{} {} → {}", u.name, u.from, u.to))
            .collect();
        out.extend(
            self.added
                .iter()
                .map(|p| format!("+ {} {}", p.name, p.version)),
        );
        out.extend(
            self.removed
                .iter()
                .map(|p| format!("- {} {}", p.name, p.version)),
        );
        out
    }

    /// Only the changes whose package name contains `needle` (case ignored).
    pub fn matching(&self, needle: &str) -> Changes {
        let needle = needle.to_lowercase();
        let hit = |name: &str| name.to_lowercase().contains(&needle);
        Changes {
            added: self
                .added
                .iter()
                .filter(|p| hit(&p.name))
                .cloned()
                .collect(),
            removed: self
                .removed
                .iter()
                .filter(|p| hit(&p.name))
                .cloned()
                .collect(),
            updated: self
                .updated
                .iter()
                .filter(|u| hit(&u.name))
                .cloned()
                .collect(),
        }
    }
}

/// What a task's run changed, as recorded in its report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskChanges {
    Recorded(Changes),
    /// A listing failed, so the changes aren't known. The task itself is unaffected.
    Unavailable(String),
}

pub fn diff(before: &Packages, after: &Packages) -> Changes {
    let mut c = Changes::default();
    for (name, version) in after {
        match before.get(name) {
            None => c.added.push(Pkg {
                name: name.clone(),
                version: version.clone(),
            }),
            Some(old) if old != version => c.updated.push(Update {
                name: name.clone(),
                from: old.clone(),
                to: version.clone(),
            }),
            Some(_) => {}
        }
    }
    for (name, version) in before {
        if !after.contains_key(name) {
            c.removed.push(Pkg {
                name: name.clone(),
                version: version.clone(),
            });
        }
    }
    c
}

impl Inventory {
    fn source(self) -> Source {
        match self {
            Inventory::Dpkg => Source::Trusted("dpkg-query"),
            Inventory::Rpm => Source::Trusted("rpm"),
            Inventory::Cargo => Source::Sibling("cargo"),
            _ => Source::Task,
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Inventory::Dpkg => &[
                "-W",
                "-f",
                "${db:Status-Abbrev}\\t${binary:Package}\\t${Version}\\n",
            ],
            Inventory::Rpm => &[
                "-qa",
                "--qf",
                "%{NAME}.%{ARCH}\\t%{EPOCHNUM}:%{VERSION}-%{RELEASE}\\n",
            ],
            Inventory::Pacman => &["-Q"],
            Inventory::Brew => &["info", "--json=v2", "--installed"],
            Inventory::Snap => &["list"],
            Inventory::Flatpak => &["list", "--columns=application,version,branch"],
            Inventory::Mas => &["list"],
            Inventory::Rustup => &["toolchain", "list", "-v"],
            Inventory::Cargo => &["install", "--list"],
            Inventory::Pipx => &["list", "--json"],
            Inventory::Uv => &["tool", "list"],
            Inventory::Npm => &["ls", "-g", "--json", "--depth=0"],
            Inventory::Gh => &["extension", "list"],
            Inventory::Mise => &["ls", "--json"],
            Inventory::Nix => &["profile", "list", "--json"],
        }
    }

    /// The program to list with, given the task's program.
    pub fn program(self, task_program: &Path) -> Result<PathBuf, String> {
        match self.source() {
            Source::Task => Ok(task_program.to_path_buf()),
            Source::Trusted(name) => crate::locate::find_trusted(name),
            Source::Sibling(name) => {
                let p = task_program.with_file_name(name);
                if p.is_file() {
                    Ok(p)
                } else {
                    Err(format!("{} not found", p.display()))
                }
            }
        }
    }

    /// Lists what's installed now.
    pub fn snapshot(self, task_program: &Path) -> Result<Packages, String> {
        let program = self.program(task_program)?;
        let out = list(&program, self.args())?;
        // npm ls exits 1 over problems like extraneous packages, but still
        // prints the full list.
        if !out.0 && self != Inventory::Npm {
            return Err(format!(
                "`{} {}` failed: {}",
                program.display(),
                self.args().join(" "),
                crate::sys::sanitize(out.2.trim())
            ));
        }
        if self == Inventory::Rustup {
            return rustup_versions(&out.1);
        }
        self.parse(&out.1)
    }

    pub fn parse(self, out: &str) -> Result<Packages, String> {
        match self {
            Inventory::Dpkg => parse_dpkg(out),
            Inventory::Rpm => parse_tabbed(out, "rpm"),
            Inventory::Pacman => parse_pairs(out, "pacman"),
            Inventory::Brew => parse_brew(out),
            Inventory::Snap => parse_snap(out),
            Inventory::Flatpak => parse_flatpak(out),
            Inventory::Mas => parse_mas(out),
            Inventory::Rustup => parse_rustup_toolchains(out).map(|t| {
                t.into_iter()
                    .map(|(name, _)| (name, String::new()))
                    .collect()
            }),
            Inventory::Cargo => parse_cargo(out),
            Inventory::Pipx => parse_pipx(out),
            Inventory::Uv => parse_uv(out),
            Inventory::Npm => parse_npm(out),
            Inventory::Gh => parse_gh(out),
            Inventory::Mise => parse_mise(out),
            Inventory::Nix => parse_nix(out),
        }
    }
}

/// (succeeded, stdout, stderr).
fn list(program: &Path, args: &[&str]) -> Result<(bool, String, String), String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run {}: {e}", program.display()))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn bad(tool: &str, line: &str) -> String {
    format!(
        "unexpected {tool} output: {}",
        crate::sys::sanitize(line.trim())
    )
}

fn json(out: &str, tool: &str) -> Result<Value, String> {
    serde_json::from_str(out).map_err(|e| format!("unexpected {tool} output: {e}"))
}

// ---------------------------------------------------------------- parsers

/// `<status>\t<package>\t<version>`; only packages whose status says installed.
fn parse_dpkg(out: &str) -> Result<Packages, String> {
    let mut p = Packages::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let mut cols = line.split('\t');
        let (Some(status), Some(name), Some(version)) = (cols.next(), cols.next(), cols.next())
        else {
            return Err(bad("dpkg-query", line));
        };
        // "ii ", "hi ": second letter is the current state; `i` is installed.
        if status.chars().nth(1) == Some('i') {
            p.insert(name.to_string(), version.to_string());
        }
    }
    Ok(p)
}

/// `<name>\t<version>` per line.
fn parse_tabbed(out: &str, tool: &str) -> Result<Packages, String> {
    let mut p = Packages::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let (name, version) = line.split_once('\t').ok_or_else(|| bad(tool, line))?;
        p.insert(name.to_string(), version.trim().to_string());
    }
    Ok(p)
}

/// `<name> <version>` per line.
fn parse_pairs(out: &str, tool: &str) -> Result<Packages, String> {
    let mut p = Packages::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let mut cols = line.split_whitespace();
        let (Some(name), Some(version)) = (cols.next(), cols.next()) else {
            return Err(bad(tool, line));
        };
        p.insert(name.to_string(), version.to_string());
    }
    Ok(p)
}

fn parse_brew(out: &str) -> Result<Packages, String> {
    let v = json(out, "brew")?;
    let mut p = Packages::new();
    for f in v["formulae"]
        .as_array()
        .ok_or_else(|| bad("brew", "no formulae"))?
    {
        let name = f["name"]
            .as_str()
            .ok_or_else(|| bad("brew", "formula without a name"))?;
        let versions: Vec<&str> = f["installed"]
            .as_array()
            .map(|a| a.iter().filter_map(|i| i["version"].as_str()).collect())
            .unwrap_or_default();
        if !versions.is_empty() {
            p.insert(name.to_string(), versions.join(", "));
        }
    }
    for c in v["casks"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let token = c["token"]
            .as_str()
            .ok_or_else(|| bad("brew", "cask without a token"))?;
        if let Some(version) = c["installed"].as_str() {
            p.insert(format!("{token} (cask)"), version.to_string());
        }
    }
    Ok(p)
}

/// `snap list`: a header, then `Name Version Rev ...`.
fn parse_snap(out: &str) -> Result<Packages, String> {
    let mut lines = out.lines().filter(|l| !l.trim().is_empty());
    let Some(header) = lines.next() else {
        return Ok(Packages::new());
    };
    if !header.starts_with("Name") {
        return Err(bad("snap", header));
    }
    let mut p = Packages::new();
    for line in lines {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 3 {
            return Err(bad("snap", line));
        }
        p.insert(
            cols[0].to_string(),
            format!("{} (rev {})", cols[1], cols[2]),
        );
    }
    Ok(p)
}

/// `<application>\t<version>\t<branch>`; apps without a version use the branch.
fn parse_flatpak(out: &str) -> Result<Packages, String> {
    let mut p = Packages::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 3 {
            return Err(bad("flatpak", line));
        }
        let version = if cols[1].trim().is_empty() {
            cols[2].trim().to_string()
        } else {
            format!("{} ({})", cols[1].trim(), cols[2].trim())
        };
        p.insert(cols[0].trim().to_string(), version);
    }
    Ok(p)
}

/// `<id>  <name>  (<version>)`.
fn parse_mas(out: &str) -> Result<Packages, String> {
    let mut p = Packages::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let line = line.trim();
        let (rest, version) = line
            .strip_suffix(')')
            .and_then(|l| l.rsplit_once('('))
            .ok_or_else(|| bad("mas", line))?;
        let (_, name) = rest
            .trim()
            .split_once(char::is_whitespace)
            .ok_or_else(|| bad("mas", line))?;
        p.insert(name.trim().to_string(), version.trim().to_string());
    }
    Ok(p)
}

/// `rustup toolchain list -v`: `<toolchain> [(default)] <path>` per line.
fn parse_rustup_toolchains(out: &str) -> Result<Vec<(String, PathBuf)>, String> {
    let mut t = Vec::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let name = line
            .split_whitespace()
            .next()
            .ok_or_else(|| bad("rustup", line))?;
        let path = line
            .split_whitespace()
            .last()
            .filter(|p| p.starts_with('/') || p.contains(":\\"))
            .ok_or_else(|| bad("rustup", line))?;
        t.push((name.to_string(), PathBuf::from(path)));
    }
    Ok(t)
}

/// Each toolchain's `rustc --version`, which changes with every update.
fn rustup_versions(out: &str) -> Result<Packages, String> {
    let mut p = Packages::new();
    for (name, dir) in parse_rustup_toolchains(out)? {
        let rustc = dir.join("bin").join("rustc");
        let (ok, stdout, _) = list(&rustc, &["--version"])?;
        let version = parse_rustc_version(&stdout)
            .filter(|_| ok)
            .ok_or_else(|| format!("could not read the version of the {name} toolchain"))?;
        p.insert(name, version);
    }
    Ok(p)
}

/// `rustc 1.100.1 (20ddd0171 2026-11-25)` → `1.100.1 (20ddd0171 2026-11-25)`.
fn parse_rustc_version(out: &str) -> Option<String> {
    out.trim()
        .strip_prefix("rustc ")
        .map(str::to_string)
        .filter(|v| !v.is_empty())
}

/// `cargo install --list`: `name vX.Y.Z[ (source)]:` then indented binaries.
fn parse_cargo(out: &str) -> Result<Packages, String> {
    let mut p = Packages::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let entry = line.strip_suffix(':').ok_or_else(|| bad("cargo", line))?;
        let (name, version) = entry.split_once(' ').ok_or_else(|| bad("cargo", line))?;
        let version = version.trim();
        p.insert(
            name.to_string(),
            version.strip_prefix('v').unwrap_or(version).to_string(),
        );
    }
    Ok(p)
}

fn parse_pipx(out: &str) -> Result<Packages, String> {
    let v = json(out, "pipx")?;
    let venvs = v["venvs"]
        .as_object()
        .ok_or_else(|| bad("pipx", "no venvs"))?;
    let mut p = Packages::new();
    for (name, venv) in venvs {
        let version = venv["metadata"]["main_package"]["package_version"]
            .as_str()
            .ok_or_else(|| bad("pipx", name))?;
        p.insert(name.clone(), version.to_string());
    }
    Ok(p)
}

/// `uv tool list`: `name vX.Y.Z` then `- executable` lines.
fn parse_uv(out: &str) -> Result<Packages, String> {
    let mut p = Packages::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        if line.starts_with('-') || line.starts_with(char::is_whitespace) {
            continue;
        }
        if line.starts_with("No tools installed") {
            break;
        }
        let mut cols = line.split_whitespace();
        let (Some(name), Some(version)) = (cols.next(), cols.next()) else {
            return Err(bad("uv", line));
        };
        let version = version.strip_prefix('v').ok_or_else(|| bad("uv", line))?;
        p.insert(name.to_string(), version.to_string());
    }
    Ok(p)
}

fn parse_npm(out: &str) -> Result<Packages, String> {
    let v = json(out, "npm")?;
    let mut p = Packages::new();
    if let Some(deps) = v["dependencies"].as_object() {
        for (name, dep) in deps {
            if let Some(version) = dep["version"].as_str() {
                p.insert(name.clone(), version.to_string());
            }
        }
    } else if !v.is_object() {
        return Err(bad("npm", "not a JSON object"));
    }
    Ok(p)
}

/// `gh extension list`: `gh <name>\t<owner/repo>\t<version>`.
fn parse_gh(out: &str) -> Result<Packages, String> {
    let mut p = Packages::new();
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 3 {
            return Err(bad("gh", line));
        }
        p.insert(cols[1].trim().to_string(), cols[2].trim().to_string());
    }
    Ok(p)
}

/// `mise ls --json`: `{ tool: [{ version, installed }, ...] }`.
fn parse_mise(out: &str) -> Result<Packages, String> {
    if out.trim().is_empty() {
        return Ok(Packages::new());
    }
    let v = json(out, "mise")?;
    let tools = v
        .as_object()
        .ok_or_else(|| bad("mise", "not a JSON object"))?;
    let mut p = Packages::new();
    for (tool, entries) in tools {
        let versions: Vec<&str> = entries
            .as_array()
            .ok_or_else(|| bad("mise", tool))?
            .iter()
            .filter(|e| e["installed"].as_bool().unwrap_or(true))
            .filter_map(|e| e["version"].as_str())
            .collect();
        if !versions.is_empty() {
            p.insert(tool.clone(), versions.join(", "));
        }
    }
    Ok(p)
}

/// `nix profile list --json`: each element's store paths, without the hash,
/// carry the name and version (`hello-2.12.1`).
fn parse_nix(out: &str) -> Result<Packages, String> {
    let v = json(out, "nix")?;
    let elements: Vec<(String, &Value)> = match &v["elements"] {
        Value::Object(m) => m.iter().map(|(k, e)| (k.clone(), e)).collect(),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let name = e["attrPath"]
                    .as_str()
                    .map_or_else(|| i.to_string(), str::to_string);
                (name, e)
            })
            .collect(),
        _ => return Err(bad("nix", "no elements")),
    };
    let mut p = Packages::new();
    for (name, e) in elements {
        let paths: Vec<String> = e["storePaths"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|s| s.rsplit('/').next())
                    .map(|base| {
                        base.split_once('-')
                            .map_or(base, |(_, rest)| rest)
                            .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default();
        if paths.is_empty() {
            return Err(bad("nix", &name));
        }
        p.insert(name, paths.join(", "));
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pk(pairs: &[(&str, &str)]) -> Packages {
        pairs
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn diffs() {
        let before = pk(&[("openssl", "3.0.13"), ("curl", "8.5"), ("old", "1")]);
        let after = pk(&[("openssl", "3.0.15"), ("curl", "8.5"), ("new", "2")]);
        let c = diff(&before, &after);
        assert_eq!(
            c.updated,
            vec![Update {
                name: "openssl".into(),
                from: "3.0.13".into(),
                to: "3.0.15".into()
            }]
        );
        assert_eq!(
            c.added,
            vec![Pkg {
                name: "new".into(),
                version: "2".into()
            }]
        );
        assert_eq!(
            c.removed,
            vec![Pkg {
                name: "old".into(),
                version: "1".into()
            }]
        );
        assert_eq!(c.summary(), "1 updated, 1 added, 1 removed");
        assert_eq!(c.lines(), ["openssl 3.0.13 → 3.0.15", "+ new 2", "- old 1"]);
        assert_eq!(c.len(), 3);
        assert!(diff(&before, &before).is_empty());
        assert_eq!(diff(&before, &before).summary(), "no changes");
        assert_eq!(c.matching("SSL").len(), 1);
        assert!(c.matching("zzz").is_empty());
        // Sorted by name, whatever order the tool printed.
        let c = diff(&Packages::new(), &pk(&[("b", "1"), ("a", "1")]));
        assert_eq!(c.added[0].name, "a");
    }

    #[test]
    fn dpkg() {
        let out = "ii \tbash-completion\t1:2.11-8\nii \tbinutils-common:amd64\t2.42-4ubuntu2.12\nrc \tgone\t1.0\nhi \theld\t2.0\n";
        let p = Inventory::Dpkg.parse(out).unwrap();
        assert_eq!(p.get("bash-completion").unwrap(), "1:2.11-8");
        assert_eq!(p.get("binutils-common:amd64").unwrap(), "2.42-4ubuntu2.12");
        assert!(!p.contains_key("gone"));
        assert!(p.contains_key("held"));
        assert!(Inventory::Dpkg.parse("").unwrap().is_empty());
        assert!(Inventory::Dpkg.parse("dpkg-query: error\n").is_err());
    }

    #[test]
    fn rpm_and_pacman() {
        let p = Inventory::Rpm
            .parse("openssl.x86_64\t1:3.0.13-1.fc40\nbash.x86_64\t0:5.2.26-3.fc40\n")
            .unwrap();
        assert_eq!(p.get("openssl.x86_64").unwrap(), "1:3.0.13-1.fc40");
        assert!(Inventory::Rpm.parse("garbage\n").is_err());
        let p = Inventory::Pacman
            .parse("bash 5.2.026-2\nlinux 6.9.7.arch1-1\n")
            .unwrap();
        assert_eq!(p.get("linux").unwrap(), "6.9.7.arch1-1");
        assert!(Inventory::Pacman.parse("lonely\n").is_err());
    }

    #[test]
    fn brew() {
        let out = r#"{"formulae":[
            {"name":"openssl@3","installed":[{"version":"3.4.0"}]},
            {"name":"python@3.12","installed":[{"version":"3.12.7"},{"version":"3.12.8"}]},
            {"name":"uninstalled","installed":[]}],
          "casks":[{"token":"firefox","installed":"133.0"},{"token":"gone","installed":null}]}"#;
        let p = Inventory::Brew.parse(out).unwrap();
        assert_eq!(p.get("openssl@3").unwrap(), "3.4.0");
        assert_eq!(p.get("python@3.12").unwrap(), "3.12.7, 3.12.8");
        assert_eq!(p.get("firefox (cask)").unwrap(), "133.0");
        assert_eq!(p.len(), 3);
        assert!(Inventory::Brew.parse("Error: not json").is_err());
        assert!(Inventory::Brew.parse("{}").is_err());
    }

    #[test]
    fn snap_flatpak_mas() {
        let snap = "Name    Version   Rev    Tracking       Publisher   Notes\ncore22  20240408  1380   latest/stable  canonical✓  base\nfirefox 133.0     5437   latest/stable  mozilla✓    -\n";
        let p = Inventory::Snap.parse(snap).unwrap();
        assert_eq!(p.get("firefox").unwrap(), "133.0 (rev 5437)");
        assert!(Inventory::Snap.parse("").unwrap().is_empty());
        assert!(
            Inventory::Snap
                .parse("error: cannot communicate with server\n")
                .is_err()
        );

        let fp = "org.mozilla.firefox\t133.0\tstable\norg.gnome.Platform\t\t46\n";
        let p = Inventory::Flatpak.parse(fp).unwrap();
        assert_eq!(p.get("org.mozilla.firefox").unwrap(), "133.0 (stable)");
        assert_eq!(p.get("org.gnome.Platform").unwrap(), "46");
        assert!(Inventory::Flatpak.parse("no tabs here\n").is_err());

        let mas = "497799835  Xcode            (16.2)\n1352778147 Bitwarden (2024.12.0)\n";
        let p = Inventory::Mas.parse(mas).unwrap();
        assert_eq!(p.get("Xcode").unwrap(), "16.2");
        assert_eq!(p.get("Bitwarden").unwrap(), "2024.12.0");
        assert!(Inventory::Mas.parse("Error: not signed in\n").is_err());
    }

    #[test]
    fn rustup() {
        let out = "stable-x86_64-unknown-linux-gnu (active, default) /home/u/.rustup/toolchains/stable-x86_64-unknown-linux-gnu\n1.85.0-x86_64-unknown-linux-gnu /home/u/.rustup/toolchains/1.85.0-x86_64-unknown-linux-gnu\n";
        let t = parse_rustup_toolchains(out).unwrap();
        assert_eq!(t[0].0, "stable-x86_64-unknown-linux-gnu");
        assert_eq!(
            t[1].1,
            PathBuf::from("/home/u/.rustup/toolchains/1.85.0-x86_64-unknown-linux-gnu")
        );
        assert!(parse_rustup_toolchains("no installed toolchains\n").is_err());
        assert_eq!(
            parse_rustc_version("rustc 1.100.1 (20ddd0171 2026-11-25)\n").as_deref(),
            Some("1.100.1 (20ddd0171 2026-11-25)")
        );
        assert_eq!(parse_rustc_version("error"), None);
    }

    #[test]
    fn cargo() {
        let out = "bat v0.26.1:\n    bat\ncargo-edit v0.13.11:\n    cargo-add\n    cargo-rm\nmaintain v0.4.0 (/home/u/dev/maintain):\n    maintain\n";
        let p = Inventory::Cargo.parse(out).unwrap();
        assert_eq!(p.get("bat").unwrap(), "0.26.1");
        assert_eq!(p.get("maintain").unwrap(), "0.4.0 (/home/u/dev/maintain)");
        assert_eq!(p.len(), 3);
        assert!(Inventory::Cargo.parse("").unwrap().is_empty());
        assert!(Inventory::Cargo.parse("error: something\n").is_err());
    }

    #[test]
    fn pipx_uv() {
        let out = r#"{"pipx_spec_version":"0.1","venvs":{"black":{"metadata":{"main_package":{"package":"black","package_version":"24.10.0"}}}}}"#;
        assert_eq!(
            Inventory::Pipx.parse(out).unwrap().get("black").unwrap(),
            "24.10.0"
        );
        assert!(Inventory::Pipx.parse(r#"{"venvs":{}}"#).unwrap().is_empty());
        assert!(Inventory::Pipx.parse("nope").is_err());

        let uv = "black v24.10.0\n- black\n- blackd\nruff v0.8.4\n- ruff\n";
        let p = Inventory::Uv.parse(uv).unwrap();
        assert_eq!(p.get("ruff").unwrap(), "0.8.4");
        assert_eq!(p.len(), 2);
        assert!(
            Inventory::Uv
                .parse("No tools installed\n")
                .unwrap()
                .is_empty()
        );
        assert!(Inventory::Uv.parse("error: failed to read\n").is_err());
    }

    #[test]
    fn npm() {
        let out = r#"{"name":"lib","dependencies":{"corepack":{"version":"0.37.0","overridden":false},"npm":{"version":"12.2.3","overridden":false}}}"#;
        let p = Inventory::Npm.parse(out).unwrap();
        assert_eq!(p.get("npm").unwrap(), "12.2.3");
        assert!(
            Inventory::Npm
                .parse(r#"{"name":"lib"}"#)
                .unwrap()
                .is_empty()
        );
        assert!(Inventory::Npm.parse("npm ERR!").is_err());
    }

    #[test]
    fn gh_mise_nix() {
        let p = Inventory::Gh
            .parse("gh aw\tgithub/gh-aw\tv1.4.8\n")
            .unwrap();
        assert_eq!(p.get("github/gh-aw").unwrap(), "v1.4.8");
        assert!(Inventory::Gh.parse("").unwrap().is_empty());
        assert!(Inventory::Gh.parse("gh aw\n").is_err());

        let mise = r#"{"node":[{"version":"22.12.0","installed":true},{"version":"23.0.0","installed":false}],"python":[{"version":"3.13.1"}]}"#;
        let p = Inventory::Mise.parse(mise).unwrap();
        assert_eq!(p.get("node").unwrap(), "22.12.0");
        assert_eq!(p.get("python").unwrap(), "3.13.1");
        assert!(Inventory::Mise.parse("").unwrap().is_empty());
        assert!(Inventory::Mise.parse("[1]").is_err());

        let nix = r#"{"elements":{"hello":{"storePaths":["/nix/store/abc123-hello-2.12.1"]}},"version":3}"#;
        assert_eq!(
            Inventory::Nix.parse(nix).unwrap().get("hello").unwrap(),
            "hello-2.12.1"
        );
        let old = r#"{"elements":[{"attrPath":"legacyPackages.x86_64-linux.jq","storePaths":["/nix/store/h-jq-1.7.1"]}]}"#;
        assert_eq!(
            Inventory::Nix
                .parse(old)
                .unwrap()
                .get("legacyPackages.x86_64-linux.jq")
                .unwrap(),
            "jq-1.7.1"
        );
        assert!(Inventory::Nix.parse(r#"{"elements":{"x":{}}}"#).is_err());
    }

    #[test]
    fn task_changes_round_trip() {
        let c = TaskChanges::Recorded(diff(&Packages::new(), &pk(&[("a", "1")])));
        let s = serde_json::to_string(&c).unwrap();
        assert_eq!(s, r#"{"recorded":{"added":[{"name":"a","version":"1"}]}}"#);
        assert_eq!(serde_json::from_str::<TaskChanges>(&s).unwrap(), c);
        let u = TaskChanges::Unavailable("dpkg-query failed".into());
        assert_eq!(
            serde_json::to_string(&u).unwrap(),
            r#"{"unavailable":"dpkg-query failed"}"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn real_listing_of_this_machine() {
        // Smoke-tests the dpkg listing where it exists; read-only.
        if crate::locate::find_trusted("dpkg-query").is_ok() {
            let p = Inventory::Dpkg
                .snapshot(Path::new("/usr/bin/apt-get"))
                .unwrap();
            assert!(!p.is_empty());
        }
    }
}
