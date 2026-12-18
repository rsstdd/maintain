//! Detects which OS, Linux distribution and WSL environment we are running on.

use std::fs;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Mac,
    Linux,
    Other,
}

/// The `ID` and `ID_LIKE` fields of `/etc/os-release`, lowercased.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Distro {
    pub id: String,
    pub id_like: Vec<String>,
}

impl Distro {
    /// True if the distro is, or is derived from, any of `ids`.
    pub fn is_any(&self, ids: &[&str]) -> bool {
        ids.iter()
            .any(|i| self.id == *i || self.id_like.iter().any(|l| l == i))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    pub os: Os,
    pub distro: Option<Distro>,
    pub wsl: bool,
    /// systemd is the init system (true on most Linux, and WSL with `systemd=true`).
    pub systemd: bool,
}

impl Platform {
    pub fn detect() -> Self {
        let os = if cfg!(target_os = "macos") {
            Os::Mac
        } else if cfg!(target_os = "linux") {
            Os::Linux
        } else {
            Os::Other
        };

        if os != Os::Linux {
            return Self {
                os,
                distro: None,
                wsl: false,
                systemd: false,
            };
        }

        let distro = fs::read_to_string("/etc/os-release")
            .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
            .ok()
            .map(|s| parse_os_release(&s));
        let wsl = std::env::var_os("WSL_DISTRO_NAME").is_some()
            || fs::read_to_string("/proc/sys/kernel/osrelease")
                .map(|s| is_wsl_kernel(&s))
                .unwrap_or(false);

        let systemd = std::path::Path::new("/run/systemd/system").is_dir();

        Self {
            os,
            distro,
            wsl,
            systemd,
        }
    }

    #[cfg(test)]
    pub fn test_linux(os_release: &str, wsl: bool) -> Self {
        Self {
            os: Os::Linux,
            distro: Some(parse_os_release(os_release)),
            wsl,
            systemd: true,
        }
    }

    #[cfg(test)]
    pub fn test_mac() -> Self {
        Self {
            os: Os::Mac,
            distro: None,
            wsl: false,
            systemd: false,
        }
    }

    pub fn describe(&self) -> String {
        match self.os {
            Os::Mac => "macOS".into(),
            Os::Other => "unsupported OS".into(),
            Os::Linux => {
                let id = self.distro.as_ref().map_or("unknown distro", |d| &d.id);
                if self.wsl {
                    format!("Linux ({id}, WSL)")
                } else {
                    format!("Linux ({id})")
                }
            }
        }
    }
}

/// WSL kernels report a release like `6.6.87.2-microsoft-standard-WSL2`.
pub fn is_wsl_kernel(osrelease: &str) -> bool {
    osrelease.to_ascii_lowercase().contains("microsoft")
}

pub fn parse_os_release(contents: &str) -> Distro {
    let mut distro = Distro::default();
    for line in contents.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
        match key.trim() {
            "ID" => distro.id = value.to_ascii_lowercase(),
            "ID_LIKE" => {
                distro.id_like = value
                    .split_whitespace()
                    .map(str::to_ascii_lowercase)
                    .collect()
            }
            _ => {}
        }
    }
    distro
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl_kernel_strings() {
        assert!(is_wsl_kernel("6.18.58.1-microsoft-standard-WSL2\n"));
        assert!(is_wsl_kernel("4.4.0-19041-Microsoft"));
        assert!(!is_wsl_kernel("6.8.0-49-generic"));
    }

    #[test]
    fn ubuntu() {
        let d =
            parse_os_release("NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nID=ubuntu\nID_LIKE=debian\n");
        assert_eq!(d.id, "ubuntu");
        assert_eq!(d.id_like, ["debian"]);
        assert!(d.is_any(&["debian"]));
    }

    #[test]
    fn fedora_has_no_id_like() {
        let d = parse_os_release("NAME=\"Fedora Linux\"\nID=fedora\nVERSION_ID=41\n");
        assert_eq!(d.id, "fedora");
        assert!(d.id_like.is_empty());
        assert!(!d.is_any(&["debian", "ubuntu"]));
    }

    #[test]
    fn arch() {
        let d = parse_os_release("NAME=\"Arch Linux\"\nID=arch\n");
        assert!(d.is_any(&["arch"]));
    }

    #[test]
    fn opensuse_quoted_multi_id_like() {
        let d = parse_os_release(
            "ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n# comment\n\n",
        );
        assert_eq!(d.id, "opensuse-tumbleweed");
        assert_eq!(d.id_like, ["opensuse", "suse"]);
        assert!(d.is_any(&["suse"]));
    }

    #[test]
    fn describe() {
        let p = Platform::test_linux("ID=ubuntu", true);
        assert_eq!(p.describe(), "Linux (ubuntu, WSL)");
    }
}
