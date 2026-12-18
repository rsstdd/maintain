//! Built-in tasks (package managers, dev tools, cleanup, Windows side) and
//! which platforms they apply to.

use std::path::Path;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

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
            group,
            dynamic: None,
            steps: steps
                .iter()
                .map(|s| s.iter().map(|a| a.to_string()).collect())
                .collect(),
        }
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
        }
    }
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
            out.push(Manager::new(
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
            ));
        } else if d.is_any(&["fedora", "rhel", "centos"]) {
            out.push(Manager::new(
                G,
                "dnf",
                "dnf",
                true,
                &[
                    &["upgrade", "--refresh", "-y"],
                    &["autoremove", "-y"],
                    &["clean", "packages"],
                ],
            ));
        } else if d.is_any(&["arch"]) {
            out.push(Manager::new(
                G,
                "pacman",
                "pacman",
                true,
                &[&["-Syu", "--noconfirm"], &["-Sc", "--noconfirm"]],
            ));
        } else if d.is_any(&["suse", "opensuse"]) {
            out.push(Manager::new(
                G,
                "zypper",
                "zypper",
                true,
                &[&["refresh"], &["update", "-y"]],
            ));
        }
    }

    if mac || linux {
        let mut steps: Vec<&[&str]> = vec![&["update"], &["upgrade"]];
        if mac {
            steps.push(&["upgrade", "--cask"]);
        }
        steps.extend([&["missing"][..], &["cleanup"], &["autoremove"], &["doctor"]]);
        out.push(Manager::new(G, "brew", "brew", false, &steps));
    }

    if linux {
        out.push(Manager::new(G, "snap", "snap", true, &[&["refresh"]]));
        out.push(Manager::new(
            G,
            "flatpak",
            "flatpak",
            false,
            &[&["update", "-y"], &["uninstall", "--unused", "-y"]],
        ));
    }

    if mac {
        out.push(Manager::new(G, "mas", "mas", false, &[&["upgrade"]]));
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
        Manager::new(G, "rustup", "rustup", false, &[&["update"]]),
        Manager::new(
            G,
            "cargo-update",
            "cargo-install-update",
            false,
            &[&["install-update", "-a"]],
        ),
        Manager::new(G, "pipx", "pipx", false, &[&["upgrade-all"]]),
        Manager::new(G, "uv-tools", "uv", false, &[&["tool", "upgrade", "--all"]]),
        Manager::new(G, "npm-global", "npm", false, &[&["update", "-g"]]),
        Manager::new(
            G,
            "gh-extensions",
            "gh",
            false,
            &[&["extension", "upgrade", "--all"]],
        ),
        Manager::new(G, "mise", "mise", false, &[&["upgrade"]]),
        Manager::new(G, "asdf", "asdf", false, &[&["plugin", "update", "--all"]]),
        // Nix setups vary too much (flakes, home-manager, nix-darwin) to run by default.
        Manager::new(G, "nix", "nix", false, &[&["profile", "upgrade", "--all"]]).opt_in(),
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
    fn group_names_round_trip() {
        for g in Group::ALL {
            assert_eq!(Group::parse(g.name()), Some(g));
        }
        assert_eq!(Group::parse("apt"), None);
    }
}
