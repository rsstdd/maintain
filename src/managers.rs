//! The built-in package managers and which platforms they apply to.

use crate::platform::{Os, Platform};

/// Every built-in manager name on any platform. Config files and `--only`/`--skip`
/// may name any of these, so one dotfile works on every machine.
pub const ALL_NAMES: &[&str] = &[
    "apt",
    "dnf",
    "pacman",
    "zypper",
    "brew",
    "snap",
    "flatpak",
    "mas",
    "softwareupdate",
    "rustup",
    "winget",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manager {
    pub name: String,
    /// Executable name looked up on PATH.
    pub program: String,
    /// Run each step through `sudo` when not already root.
    pub sudo: bool,
    /// Runs without being named in `--only`.
    pub default_enabled: bool,
    /// A Windows program reached through WSL interop (lives under `/mnt/<drive>/`).
    pub windows_side: bool,
    /// One argument list per step.
    pub steps: Vec<Vec<String>>,
}

impl Manager {
    fn new(name: &str, program: &str, sudo: bool, steps: &[&[&str]]) -> Self {
        Self {
            name: name.into(),
            program: program.into(),
            sudo,
            default_enabled: true,
            windows_side: false,
            steps: steps
                .iter()
                .map(|s| s.iter().map(|a| a.to_string()).collect())
                .collect(),
        }
    }
}

/// The managers that apply to `platform`, in the order they run.
pub fn builtin(platform: &Platform) -> Vec<Manager> {
    let mac = platform.os == Os::Mac;
    let linux = platform.os == Os::Linux;
    let mut out = Vec::new();

    if let (true, Some(d)) = (linux, &platform.distro) {
        if d.is_any(&["debian", "ubuntu"]) {
            out.push(Manager::new(
                "apt",
                "apt-get",
                true,
                &[
                    &["update"],
                    &["upgrade", "-y"],
                    &["dist-upgrade", "-y"],
                    &["autoremove", "-y"],
                    &["autoclean"],
                ],
            ));
        } else if d.is_any(&["fedora", "rhel", "centos"]) {
            out.push(Manager::new(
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
                "pacman",
                "pacman",
                true,
                &[&["-Syu", "--noconfirm"], &["-Sc", "--noconfirm"]],
            ));
        } else if d.is_any(&["suse", "opensuse"]) {
            out.push(Manager::new(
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
        out.push(Manager::new("brew", "brew", false, &steps));
    }

    if linux {
        out.push(Manager::new("snap", "snap", true, &[&["refresh"]]));
        out.push(Manager::new(
            "flatpak",
            "flatpak",
            false,
            &[&["update", "-y"], &["uninstall", "--unused", "-y"]],
        ));
    }

    if mac {
        out.push(Manager::new("mas", "mas", false, &[&["upgrade"]]));
        // List only: installing OS updates can force a restart, so that stays manual.
        out.push(Manager::new(
            "softwareupdate",
            "softwareupdate",
            false,
            &[&["-l"]],
        ));
    }

    out.push(Manager::new("rustup", "rustup", false, &[&["update"]]));

    if platform.wsl {
        let mut winget = Manager::new(
            "winget",
            "winget.exe",
            false,
            &[&[
                "upgrade",
                "--all",
                "--accept-source-agreements",
                "--accept-package-agreements",
            ]],
        );
        winget.windows_side = true;
        winget.default_enabled = false;
        out.push(winget);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::parse_os_release;

    fn linux(os_release: &str, wsl: bool) -> Platform {
        Platform {
            os: Os::Linux,
            distro: Some(parse_os_release(os_release)),
            wsl,
        }
    }

    fn names(ms: &[Manager]) -> Vec<&str> {
        ms.iter().map(|m| m.name.as_str()).collect()
    }

    #[test]
    fn macos() {
        let ms = builtin(&Platform {
            os: Os::Mac,
            distro: None,
            wsl: false,
        });
        assert_eq!(names(&ms), ["brew", "mas", "softwareupdate", "rustup"]);
        assert!(
            ms[0]
                .steps
                .contains(&vec!["upgrade".into(), "--cask".into()])
        );
    }

    #[test]
    fn ubuntu_wsl() {
        let ms = builtin(&linux("ID=ubuntu\nID_LIKE=debian", true));
        assert_eq!(
            names(&ms),
            ["apt", "brew", "snap", "flatpak", "rustup", "winget"]
        );
        let winget = ms.last().unwrap();
        assert!(!winget.default_enabled);
        assert!(winget.windows_side);
        let brew = &ms[1];
        assert!(!brew.steps.iter().any(|s| s.contains(&"--cask".into())));
    }

    #[test]
    fn plain_linux_has_no_winget() {
        let ms = builtin(&linux("ID=debian", false));
        assert!(!names(&ms).contains(&"winget"));
    }

    #[test]
    fn fedora_uses_dnf() {
        let ms = builtin(&linux("ID=fedora", false));
        assert_eq!(ms[0].name, "dnf");
        assert!(!names(&ms).contains(&"apt"));
    }

    #[test]
    fn arch_and_suse() {
        assert_eq!(builtin(&linux("ID=arch", false))[0].name, "pacman");
        assert_eq!(
            builtin(&linux("ID=opensuse-leap\nID_LIKE=\"suse opensuse\"", false))[0].name,
            "zypper"
        );
    }

    #[test]
    fn every_builtin_name_is_known() {
        let platforms = [
            Platform {
                os: Os::Mac,
                distro: None,
                wsl: false,
            },
            linux("ID=ubuntu", true),
            linux("ID=fedora", false),
            linux("ID=arch", false),
            linux("ID=opensuse", false),
        ];
        for p in &platforms {
            for m in builtin(p) {
                assert!(ALL_NAMES.contains(&m.name.as_str()), "{}", m.name);
            }
        }
    }
}
