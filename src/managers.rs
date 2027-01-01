//! Built-in tasks (package managers, dev tools, cleanup, Windows side) and
//! which platforms they apply to.

use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::inventory::Inventory;
use crate::platform::{Os, Platform};

/// Every built-in task name on any platform. Config files and `--only`/`--skip`/`--with`
/// may name any of these, so one dotfile works on every machine.
pub const ALL_NAMES: &[&str] = &[
    // updates
    "apt",
    "dnf",
    "pacman",
    "zypper",
    "brew",
    "snap",
    "flatpak",
    "mas",
    "softwareupdate",
    // dev
    "rustup",
    "cargo-update",
    "pipx",
    "uv-tools",
    "npm-global",
    "gh-extensions",
    "mise",
    "asdf",
    "nix",
    // cleanup
    "journal",
    "snap-revisions",
    "uv-cache",
    "pip-cache",
    "npm-cache",
    "cargo-cache",
    "docker-prune",
    "fstrim",
    // windows
    "winget",
    "wsl-update",
    "store-apps",
    "defender-signatures",
    "defender-scan",
    "windows-temp",
];

/// Quick scan only when the last one is a week old; scans take minutes.
const DEFENDER_SCAN: &str = "$ErrorActionPreference = 'Stop'; \
    $age = (Get-MpComputerStatus).QuickScanAge; \
    if ($age -lt 7) { \"last quick scan $age day(s) ago; skipping\" } \
    else { Start-MpScan -ScanType QuickScan; 'quick scan finished' }";

/// Deletes files in the Windows user's temp folder untouched for a week, then
/// folders that were already old and are now empty. Never follows junctions or
/// symlinks out of the folder; files in use are left alone.
const WINDOWS_TEMP: &str = r#"
$ErrorActionPreference = 'Stop'
$root = [IO.Path]::GetTempPath()
if (-not $root -or -not (Test-Path -LiteralPath $root) -or $root -notlike "$env:USERPROFILE\*") {
  throw "unexpected temp folder: $root"
}
$cut = (Get-Date).AddDays(-7); $n = @{ files = 0; bytes = 0 }
function Clean($dir) {
  foreach ($i in Get-ChildItem -LiteralPath $dir -Force -ErrorAction SilentlyContinue) {
    if ($i.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
    $old = $i.LastWriteTime -lt $cut
    if ($i.PSIsContainer) {
      Clean $i.FullName
      if ($old -and -not (Get-ChildItem -LiteralPath $i.FullName -Force -ErrorAction SilentlyContinue | Select-Object -First 1)) {
        Remove-Item -LiteralPath $i.FullName -Force -ErrorAction SilentlyContinue
      }
    } elseif ($old) {
      $len = $i.Length
      try { Remove-Item -LiteralPath $i.FullName -Force; $n.files++; $n.bytes += $len } catch {}
    }
  }
}
Clean $root
"removed $($n.files) file(s), $([math]::Round($n.bytes / 1MB)) MB"
"#;

/// apt `-o <option>`.
const APT_OPT: &str = "-o";
const APT_WAIT_FOR_LOCK: &str = "DPkg::Lock::Timeout=600";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    Updates,
    Dev,
    Cleanup,
    Windows,
}

impl Group {
    pub const ALL: [Group; 4] = [Group::Updates, Group::Dev, Group::Cleanup, Group::Windows];

    pub fn name(self) -> &'static str {
        match self {
            Group::Updates => "updates",
            Group::Dev => "dev",
            Group::Cleanup => "cleanup",
            Group::Windows => "windows",
        }
    }

    pub fn parse(s: &str) -> Option<Group> {
        Group::ALL.into_iter().find(|g| g.name() == s)
    }
}

/// Steps that can only be worked out at run time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dynamic {
    /// One `snap remove <name> --revision=<rev>` per disabled revision.
    SnapRevisions,
    /// The static steps, but only if the Docker daemon is reachable.
    DockerRunning,
    /// The static steps, after updating mise itself if it can do that.
    MiseSelfUpdate,
}

/// How a tool can be told to skip releases newer than some age, so a
/// compromised release is usually pulled before it's ever installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delay {
    /// `--min-release-age=<days>` (npm 11.10 and later).
    Npm,
    /// `--exclude-newer <timestamp>`.
    Uv,
}

/// A read-only command that counts the updates a tool would install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    NpmOutdated,
    UvOutdated,
    CargoUpdateList,
    MiseOutdated,
    GhDryRun,
}

/// First npm with `min-release-age`.
const NPM_DELAY_SINCE: (u32, u32) = (11, 10);

pub fn npm_supports_delay(version: &str) -> bool {
    let mut parts = version.trim().trim_start_matches('v').split('.');
    let mut next = || parts.next().and_then(|p| p.parse::<u32>().ok());
    matches!((next(), next()), (Some(maj), Some(min)) if (maj, min) >= NPM_DELAY_SINCE)
}

/// Arguments that hold back releases newer than `days` (from `now`), or `None`
/// if this tool or installed version can't.
pub fn delay_args(
    delay: Delay,
    days: u32,
    now: jiff::Timestamp,
    npm_version: impl FnOnce() -> Option<String>,
) -> Option<Vec<String>> {
    match delay {
        Delay::Npm => npm_version()
            .filter(|v| npm_supports_delay(v))
            .map(|_| vec![format!("--min-release-age={days}")]),
        Delay::Uv => {
            let cutoff = now
                .checked_sub(jiff::SignedDuration::from_hours(i64::from(days) * 24))
                .ok()?;
            Some(vec![
                "--exclude-newer".into(),
                cutoff.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
            ])
        }
    }
}

impl Check {
    fn args(self) -> &'static [&'static str] {
        match self {
            Check::NpmOutdated => &["outdated", "-g", "--json"],
            Check::UvOutdated => &["tool", "list", "--outdated"],
            Check::CargoUpdateList => &["install-update", "-l"],
            Check::MiseOutdated => &["outdated", "--json"],
            Check::GhDryRun => &["extension", "upgrade", "--all", "--dry-run"],
        }
    }

    /// Updates waiting, from the command's output.
    pub fn count(self, out: &str) -> Option<usize> {
        match self {
            Check::NpmOutdated | Check::MiseOutdated => {
                if out.trim().is_empty() {
                    return Some(0);
                }
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(out)
                    .ok()
                    .map(|m| m.len())
            }
            Check::UvOutdated => Some(out.lines().filter(|l| l.contains("[latest:")).count()),
            Check::CargoUpdateList => Some(
                out.lines()
                    .filter(|l| l.split_whitespace().last() == Some("Yes"))
                    .count(),
            ),
            Check::GhDryRun => Some(
                out.lines()
                    .filter(|l| l.contains("would have upgraded"))
                    .count(),
            ),
        }
    }

    /// Runs the check; `None` if it couldn't tell.
    pub fn run(self, program: &Path) -> Option<usize> {
        // Some of these exit 1 when updates are waiting, so read stdout either way.
        let out = Command::new(program)
            .args(self.args())
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        // gh reports its dry run on stderr; JSON checks must stay stdout only.
        if self == Check::GhDryRun {
            text.push_str(&String::from_utf8_lossy(&out.stderr));
        }
        self.count(&text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manager {
    pub name: String,
    /// Executable name looked up on PATH.
    pub program: String,
    /// Run each step through `sudo` when not already root.
    pub sudo: bool,
    /// Runs without being named in `--only`/`--with`.
    pub default_enabled: bool,
    /// A Windows program reached through WSL interop (lives under `/mnt/<drive>/`).
    pub windows_side: bool,
    /// A program under `C:\\Windows\\System32`, used from there instead of PATH.
    pub fixed: Option<&'static str>,
    /// Lets the tool skip too-new releases.
    pub delay: Option<Delay>,
    /// Counts waiting updates without installing them.
    pub check: Option<Check>,
    /// Lists what's installed, so a run records what the task changed.
    pub inventory: Option<Inventory>,
    pub group: Group,
    pub dynamic: Option<Dynamic>,
    /// One argument list per step.
    pub steps: Vec<Vec<String>>,
}

impl Manager {
    fn new(group: Group, name: &str, program: &str, sudo: bool, steps: &[&[&str]]) -> Self {
        Self {
            name: name.into(),
            program: program.into(),
            sudo,
            default_enabled: true,
            windows_side: false,
            fixed: None,
            delay: None,
            check: None,
            inventory: None,
            group,
            dynamic: None,
            steps: steps
                .iter()
                .map(|s| s.iter().map(|a| a.to_string()).collect())
                .collect(),
        }
    }

    fn delay(mut self, d: Delay) -> Self {
        self.delay = Some(d);
        self
    }

    fn check(mut self, c: Check) -> Self {
        self.check = Some(c);
        self
    }

    fn inventory(mut self, i: Inventory) -> Self {
        self.inventory = Some(i);
        self
    }

    fn opt_in(mut self) -> Self {
        self.default_enabled = false;
        self
    }

    fn dynamic(mut self, d: Dynamic) -> Self {
        self.dynamic = Some(d);
        self
    }

    /// A PowerShell script run through `powershell.exe`, as the Windows user.
    fn powershell(group: Group, name: &str, script: &str) -> Self {
        Self::new(
            group,
            name,
            "powershell.exe",
            false,
            &[&["-NoProfile", "-NonInteractive", "-Command", script]],
        )
        .fixed(crate::sys::POWERSHELL)
    }

    /// A Windows system program, used from System32 rather than found on PATH.
    fn fixed(mut self, rel: &'static str) -> Self {
        self.fixed = Some(rel);
        self.windows()
    }

    fn windows(mut self) -> Self {
        self.windows_side = true;
        self
    }

    /// The steps to run now. Dynamic tasks may return none ("nothing to do").
    pub fn expand(&self, program: &Path) -> Vec<Vec<String>> {
        match self.dynamic {
            None => self.steps.clone(),
            Some(Dynamic::SnapRevisions) => Command::new(program)
                .args(["list", "--all"])
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    parse_snap_disabled(&String::from_utf8_lossy(&o.stdout))
                        .into_iter()
                        .map(|(name, rev)| vec!["remove".into(), name, format!("--revision={rev}")])
                        .collect()
                })
                .unwrap_or_default(),
            Some(Dynamic::DockerRunning) => {
                let up = Command::new(program)
                    .arg("info")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if up { self.steps.clone() } else { Vec::new() }
            }
            Some(Dynamic::MiseSelfUpdate) => {
                // Exits 1 when it finds any problem, so read stdout either way.
                let can = Command::new(program)
                    .args(["doctor", "--json"])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .output()
                    .is_ok_and(|o| mise_can_self_update(&String::from_utf8_lossy(&o.stdout)));
                let mut steps = self.steps.clone();
                if can {
                    // Plugins come straight from git repos, unreviewed.
                    steps.insert(
                        0,
                        ["self-update", "--yes", "--no-plugins"]
                            .map(String::from)
                            .to_vec(),
                    );
                }
                steps
            }
        }
    }
}

/// Whether `mise doctor --json` says mise can update itself. It can't when a
/// package manager such as Homebrew installed it, and that one updates it then.
fn mise_can_self_update(doctor: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(doctor)
        .is_ok_and(|v| v["self_update_available"] == true)
}

/// `(name, revision)` of every disabled revision in `snap list --all` output.
pub fn parse_snap_disabled(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .skip(1)
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            let notes = cols.last()?;
            (cols.len() >= 4 && notes.split(',').any(|n| n == "disabled"))
                .then(|| (cols[0].to_string(), cols[2].to_string()))
        })
        .collect()
}

/// The tasks that apply to `platform`, in the order they run.
pub fn builtin(platform: &Platform) -> Vec<Manager> {
    let mut out = updates(platform);
    out.extend(dev(platform));
    out.extend(cleanup(platform));
    out.extend(windows(platform));
    out
}

fn updates(p: &Platform) -> Vec<Manager> {
    use Group::Updates as G;
    let mac = p.os == Os::Mac;
    let linux = p.os == Os::Linux;
    let mut out = Vec::new();

    if let (true, Some(d)) = (linux, &p.distro) {
        if d.is_any(&["debian", "ubuntu"]) {
            out.push(
                Manager::new(
                    G,
                    "apt",
                    "apt-get",
                    true,
                    // Safe to run unattended:
                    // - wait for the dpkg lock (Ubuntu's unattended-upgrades may hold it)
                    // - keep locally edited config files instead of prompting
                    // - `upgrade --with-new-pkgs` installs new dependencies (e.g. kernels)
                    //   but, unlike dist-upgrade, never removes packages
                    &[
                        &[APT_OPT, APT_WAIT_FOR_LOCK, "update"],
                        &[
                            APT_OPT,
                            APT_WAIT_FOR_LOCK,
                            APT_OPT,
                            "Dpkg::Options::=--force-confdef",
                            APT_OPT,
                            "Dpkg::Options::=--force-confold",
                            "upgrade",
                            "--with-new-pkgs",
                            "-y",
                        ],
                        &[APT_OPT, APT_WAIT_FOR_LOCK, "autoremove", "-y"],
                        &[APT_OPT, APT_WAIT_FOR_LOCK, "autoclean"],
                    ],
                )
                .inventory(Inventory::Dpkg),
            );
        } else if d.is_any(&["fedora", "rhel", "centos"]) {
            out.push(
                Manager::new(
                    G,
                    "dnf",
                    "dnf",
                    true,
                    &[
                        &["upgrade", "--refresh", "-y"],
                        &["autoremove", "-y"],
                        &["clean", "packages"],
                    ],
                )
                .inventory(Inventory::Rpm),
            );
        } else if d.is_any(&["arch"]) {
            out.push(
                Manager::new(
                    G,
                    "pacman",
                    "pacman",
                    true,
                    &[&["-Syu", "--noconfirm"], &["-Sc", "--noconfirm"]],
                )
                .inventory(Inventory::Pacman),
            );
        } else if d.is_any(&["suse", "opensuse"]) {
            out.push(
                Manager::new(
                    G,
                    "zypper",
                    "zypper",
                    true,
                    &[&["refresh"], &["update", "-y"]],
                )
                .inventory(Inventory::Rpm),
            );
        }
    }

    if mac || linux {
        let mut steps: Vec<&[&str]> = vec![&["update"], &["upgrade"]];
        if mac {
            steps.push(&["upgrade", "--cask"]);
        }
        steps.extend([&["missing"][..], &["cleanup"], &["autoremove"], &["doctor"]]);
        out.push(Manager::new(G, "brew", "brew", false, &steps).inventory(Inventory::Brew));
    }

    if linux {
        out.push(Manager::new(G, "snap", "snap", true, &[&["refresh"]]).inventory(Inventory::Snap));
        out.push(
            Manager::new(
                G,
                "flatpak",
                "flatpak",
                false,
                &[&["update", "-y"], &["uninstall", "--unused", "-y"]],
            )
            .inventory(Inventory::Flatpak),
        );
    }

    if mac {
        out.push(Manager::new(G, "mas", "mas", false, &[&["upgrade"]]).inventory(Inventory::Mas));
        // List only: installing OS updates can force a restart, so that stays manual.
        out.push(Manager::new(
            G,
            "softwareupdate",
            "softwareupdate",
            false,
            &[&["-l"]],
        ));
    }
    out
}

fn dev(_: &Platform) -> Vec<Manager> {
    use Group::Dev as G;
    vec![
        Manager::new(G, "rustup", "rustup", false, &[&["update"]]).inventory(Inventory::Rustup),
        Manager::new(
            G,
            "cargo-update",
            "cargo-install-update",
            false,
            &[&["install-update", "-a"]],
        )
        .inventory(Inventory::Cargo)
        .check(Check::CargoUpdateList),
        Manager::new(G, "pipx", "pipx", false, &[&["upgrade-all"]]).inventory(Inventory::Pipx),
        Manager::new(G, "uv-tools", "uv", false, &[&["tool", "upgrade", "--all"]])
            .inventory(Inventory::Uv)
            .delay(Delay::Uv)
            .check(Check::UvOutdated),
        // Install scripts are how npm worms spread; `npm_ignore_scripts = false`
        // in the config turns them back on.
        Manager::new(
            G,
            "npm-global",
            "npm",
            false,
            &[&["update", "-g", "--ignore-scripts"]],
        )
        .inventory(Inventory::Npm)
        .delay(Delay::Npm)
        .check(Check::NpmOutdated),
        // Extensions and plugins come straight from git repos, unreviewed.
        Manager::new(
            G,
            "gh-extensions",
            "gh",
            false,
            &[&["extension", "upgrade", "--all"]],
        )
        .inventory(Inventory::Gh)
        .check(Check::GhDryRun)
        .opt_in(),
        Manager::new(G, "mise", "mise", false, &[&["upgrade"]])
            .inventory(Inventory::Mise)
            .check(Check::MiseOutdated)
            .dynamic(Dynamic::MiseSelfUpdate),
        Manager::new(G, "asdf", "asdf", false, &[&["plugin", "update", "--all"]]).opt_in(),
        // Nix setups vary too much (flakes, home-manager, nix-darwin) to run by default.
        Manager::new(G, "nix", "nix", false, &[&["profile", "upgrade", "--all"]])
            .inventory(Inventory::Nix)
            .opt_in(),
    ]
}

fn cleanup(p: &Platform) -> Vec<Manager> {
    use Group::Cleanup as G;
    let linux = p.os == Os::Linux;
    let mut out = Vec::new();

    if linux && p.systemd {
        out.push(Manager::new(
            G,
            "journal",
            "journalctl",
            true,
            &[&["--vacuum-time=4w"]],
        ));
    }
    if linux {
        out.push(
            Manager::new(G, "snap-revisions", "snap", true, &[]).dynamic(Dynamic::SnapRevisions),
        );
    }
    out.extend([
        Manager::new(G, "uv-cache", "uv", false, &[&["cache", "prune"]]),
        Manager::new(G, "pip-cache", "pip3", false, &[&["cache", "purge"]]),
        Manager::new(G, "npm-cache", "npm", false, &[&["cache", "verify"]]),
        Manager::new(G, "cargo-cache", "cargo-cache", false, &[&["--autoclean"]]),
        // Only unused images and build cache. Never containers (a stopped
        // container can hold data) and never volumes.
        Manager::new(
            G,
            "docker-prune",
            "docker",
            false,
            &[&["image", "prune", "-f"], &["builder", "prune", "-f"]],
        )
        .dynamic(Dynamic::DockerRunning),
    ]);
    if p.wsl {
        // Lets the WSL disk image hand freed space back to Windows.
        out.push(Manager::new(G, "fstrim", "fstrim", true, &[&["-v", "/"]]));
    }
    out
}

fn windows(p: &Platform) -> Vec<Manager> {
    use Group::Windows as G;
    if !p.wsl {
        return Vec::new();
    }
    vec![
        Manager::new(
            G,
            "winget",
            "winget.exe",
            false,
            &[&[
                "upgrade",
                "--all",
                "--accept-source-agreements",
                "--accept-package-agreements",
            ]],
        )
        .windows()
        .opt_in(),
        Manager::new(G, "wsl-update", "wsl.exe", false, &[&["--update"]])
            .fixed(crate::sys::WSL)
            .opt_in(),
        // Microsoft Store apps, which winget doesn't update.
        Manager::new(
            G,
            "store-apps",
            "store.exe",
            false,
            &[&["updates", "--apply", "true", "--format", "jsonl"]],
        )
        .windows()
        .opt_in(),
        Manager::powershell(G, "defender-signatures", "Update-MpSignature").opt_in(),
        Manager::powershell(G, "defender-scan", DEFENDER_SCAN).opt_in(),
        Manager::powershell(G, "windows-temp", WINDOWS_TEMP).opt_in(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(ms: &[Manager]) -> Vec<&str> {
        ms.iter().map(|m| m.name.as_str()).collect()
    }

    fn get<'a>(ms: &'a [Manager], name: &str) -> &'a Manager {
        ms.iter().find(|m| m.name == name).unwrap()
    }

    #[test]
    fn macos() {
        let ms = builtin(&Platform::test_mac());
        let n = names(&ms);
        assert_eq!(&n[..4], ["brew", "mas", "softwareupdate", "rustup"]);
        assert!(!n.contains(&"journal") && !n.contains(&"winget") && !n.contains(&"fstrim"));
        assert!(
            get(&ms, "brew")
                .steps
                .contains(&vec!["upgrade".into(), "--cask".into()])
        );
    }

    #[test]
    fn ubuntu_wsl() {
        let ms = builtin(&Platform::test_linux("ID=ubuntu\nID_LIKE=debian", true));
        let n = names(&ms);
        assert_eq!(&n[..4], ["apt", "brew", "snap", "flatpak"]);
        for name in [
            "journal",
            "snap-revisions",
            "fstrim",
            "docker-prune",
            "rustup",
        ] {
            assert!(get(&ms, name).default_enabled, "{name}");
        }
        for name in [
            "winget",
            "wsl-update",
            "store-apps",
            "defender-signatures",
            "defender-scan",
            "windows-temp",
        ] {
            let m = get(&ms, name);
            assert!(!m.default_enabled && m.windows_side && m.group == Group::Windows);
        }
        assert!(!get(&ms, "nix").default_enabled);
        assert!(
            !get(&ms, "brew")
                .steps
                .iter()
                .any(|s| s.contains(&"--cask".into()))
        );
    }

    #[test]
    fn plain_linux_has_no_wsl_tasks() {
        let n = names(&builtin(&Platform::test_linux("ID=debian", false))).join(",");
        assert!(!n.contains("winget") && !n.contains("fstrim") && !n.contains("wsl-update"));
    }

    #[test]
    fn distro_specific_updates() {
        assert_eq!(
            builtin(&Platform::test_linux("ID=fedora", false))[0].name,
            "dnf"
        );
        assert_eq!(
            builtin(&Platform::test_linux("ID=arch", false))[0].name,
            "pacman"
        );
        assert_eq!(
            builtin(&Platform::test_linux(
                "ID=opensuse-leap\nID_LIKE=\"suse opensuse\"",
                false
            ))[0]
                .name,
            "zypper"
        );
    }

    #[test]
    fn every_builtin_name_is_known_and_unique() {
        for p in [
            Platform::test_mac(),
            Platform::test_linux("ID=ubuntu", true),
            Platform::test_linux("ID=fedora", false),
            Platform::test_linux("ID=arch", false),
            Platform::test_linux("ID=opensuse", false),
        ] {
            let ms = builtin(&p);
            for m in &ms {
                assert!(ALL_NAMES.contains(&m.name.as_str()), "{}", m.name);
            }
            let mut n = names(&ms);
            n.sort_unstable();
            n.dedup();
            assert_eq!(n.len(), ms.len());
        }
    }

    #[test]
    fn snap_disabled_revisions() {
        let out = "\
Name    Version         Rev    Tracking         Publisher   Notes
core20  20240111        2182   latest/stable    canonical✓  base,disabled
core20  20240416        2318   latest/stable    canonical✓  base
lxd     5.21.1-2d13beb  28463  5.21/stable/…    canonical✓  disabled
snapd   2.63            21759  latest/stable    canonical✓  snapd
";
        assert_eq!(
            parse_snap_disabled(out),
            [
                ("core20".to_string(), "2182".to_string()),
                ("lxd".to_string(), "28463".to_string())
            ]
        );
        assert!(parse_snap_disabled("").is_empty());
    }

    #[test]
    fn mise_self_update_only_where_it_can() {
        assert!(mise_can_self_update(
            r#"{"version":"2026.12.22","self_update_available":true}"#
        ));
        for no in [
            r#"{"version":"2026.12.22","self_update_available":false}"#,
            r#"{"version":"2024.1.0"}"#,
            "mise ERROR",
            "",
        ] {
            assert!(!mise_can_self_update(no), "{no}");
        }
    }

    #[test]
    fn mise_upgrades_tools_even_if_it_cannot_say() {
        let ms = builtin(&Platform::test_linux("ID=ubuntu", false));
        let mise = get(&ms, "mise");
        assert_eq!(mise.expand(Path::new("/nonexistent/mise")), mise.steps);
    }

    #[test]
    fn group_names_round_trip() {
        for g in Group::ALL {
            assert_eq!(Group::parse(g.name()), Some(g));
        }
        assert_eq!(Group::parse("apt"), None);
    }

    #[test]
    fn release_delays() {
        let now: jiff::Timestamp = "2026-12-18T15:00:00Z".parse().unwrap();
        let npm = |v: &str| {
            let v = v.to_string();
            delay_args(Delay::Npm, 3, now, move || Some(v))
        };
        assert_eq!(
            npm("11.12.1"),
            Some(vec!["--min-release-age=3".to_string()])
        );
        assert_eq!(
            npm("11.10.0\n"),
            Some(vec!["--min-release-age=3".to_string()])
        );
        assert_eq!(npm("11.9.4"), None);
        assert_eq!(npm("10.9.2"), None);
        assert_eq!(npm("garbage"), None);
        assert_eq!(delay_args(Delay::Npm, 3, now, || None), None);
        assert_eq!(
            delay_args(Delay::Uv, 3, now, || None),
            Some(vec![
                "--exclude-newer".to_string(),
                "2026-12-15T15:00:00Z".to_string()
            ])
        );
    }

    #[test]
    fn update_counts() {
        assert_eq!(
            Check::NpmOutdated.count(r#"{"typescript":{"current":"5.0.0"},"pnpm":{}}"#),
            Some(2)
        );
        assert_eq!(Check::NpmOutdated.count(""), Some(0));
        assert_eq!(Check::NpmOutdated.count("npm error"), None);
        assert_eq!(
            Check::MiseOutdated.count(r#"{"node":{"requested":"22"}}"#),
            Some(1)
        );
        assert_eq!(
            Check::UvOutdated.count(
                "ruff v0.6.0 [latest: 0.8.1]\n- ruff\nblack v24.1.0 [latest: 24.2.0]\n- black\n"
            ),
            Some(2)
        );
        assert_eq!(
            Check::CargoUpdateList.count(
                "Package         Installed  Latest   Needs update\nripgrep         v14.0.0    v14.1.1  Yes\nfd-find         v10.2.0    v10.2.0  No\n"
            ),
            Some(1)
        );
        assert_eq!(
            Check::GhDryRun.count(
                "[dash]: would have upgraded from v4.1.0 to v4.2.0\n[copilot]: already up to date\n"
            ),
            Some(1)
        );
    }

    #[test]
    fn risky_dev_tools_are_opt_in() {
        let ms = builtin(&Platform::test_linux("ID=ubuntu", false));
        for name in ["gh-extensions", "asdf", "nix"] {
            assert!(!get(&ms, name).default_enabled, "{name}");
        }
        assert!(get(&ms, "npm-global").steps[0].contains(&"--ignore-scripts".to_string()));
    }
}
