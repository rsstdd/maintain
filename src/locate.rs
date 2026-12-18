//! Finds a manager's executable on PATH.
//!
//! WSL puts Windows directories (`/mnt/c/...`) on PATH, so a plain lookup can
//! pick up a Windows `npm` or `brew` shim. Inside WSL, Linux-side managers only
//! match outside `/mnt/<drive>/`, and Windows-side managers only inside it.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// Where programs that run as root may come from, in order, whatever PATH says.
pub const TRUSTED_DIRS: &[&str] = &["/usr/sbin", "/usr/bin", "/sbin", "/bin", "/snap/bin"];

/// A program to run as root: the first copy in `TRUSTED_DIRS` that passes
/// `sys::trusted_root_path`. `Err` explains a copy that was found but rejected.
pub fn find_trusted(program: &str) -> Result<PathBuf, String> {
    find_trusted_in(program, TRUSTED_DIRS, crate::sys::trusted_root_path)
}

fn find_trusted_in(
    program: &str,
    dirs: &[&str],
    trusted: impl Fn(&Path) -> Result<PathBuf, String>,
) -> Result<PathBuf, String> {
    let mut rejected = None;
    for dir in dirs {
        let candidate = Path::new(dir).join(program);
        if !is_executable(&candidate) {
            continue;
        }
        match trusted(&candidate) {
            Ok(p) => return Ok(p),
            Err(e) => {
                rejected.get_or_insert(e);
            }
        }
    }
    Err(rejected.unwrap_or_else(|| format!("{program} not found in {}", dirs.join(", "))))
}

/// The copy of `program` that PATH would pick, if it isn't the trusted one
/// (and isn't just another name for it, like `/bin` linking to `/usr/bin`).
pub fn shadowing_copy(first_on_path: &Path, trusted: &Path) -> Option<PathBuf> {
    let same = |a: &Path, b: &Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    (!same(first_on_path, trusted)).then(|| first_on_path.to_path_buf())
}

pub fn find(program: &str, path_var: &OsStr, wsl: bool, windows_side: bool) -> Option<PathBuf> {
    find_with(program, path_var, wsl, windows_side, is_windows_mount)
}

fn find_with(
    program: &str,
    path_var: &OsStr,
    wsl: bool,
    windows_side: bool,
    is_windows: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    std::env::split_paths(path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .filter(|dir| !wsl || is_windows(dir) == windows_side)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

/// True for `/mnt/<single letter>` and anything below it.
pub fn is_windows_mount(dir: &Path) -> bool {
    let mut parts = dir.components();
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(Component::RootDir), Some(Component::Normal(mnt)), Some(Component::Normal(drive)))
            if mnt == "mnt"
                && drive.len() == 1
                && drive.to_string_lossy().chars().all(|c| c.is_ascii_alphabetic())
    )
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn make_file(dir: &Path, name: &str, mode: u32) {
        let p = dir.join(name);
        fs::write(&p, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn trusted_lookup_ignores_path_order() {
        let user = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        make_file(user.path(), "apt-get", 0o755);
        make_file(system.path(), "apt-get", 0o755);
        let (u, s) = (
            user.path().to_str().unwrap(),
            system.path().to_str().unwrap(),
        );
        let only_system = |p: &Path| {
            if p.starts_with(system.path()) {
                Ok(p.to_path_buf())
            } else {
                Err(format!("{} is owned by uid 1000, not root", p.display()))
            }
        };
        assert_eq!(
            find_trusted_in("apt-get", &[u, s], only_system),
            Ok(system.path().join("apt-get"))
        );
        let err = find_trusted_in("apt-get", &[u], only_system).unwrap_err();
        assert!(err.contains("not root"));
        assert!(
            find_trusted_in("nope", &[s], only_system)
                .unwrap_err()
                .contains("not found")
        );
    }

    #[test]
    fn shadowing() {
        let user = tempfile::tempdir().unwrap();
        make_file(user.path(), "env", 0o755);
        let fake = user.path().join("env");
        assert_eq!(shadowing_copy(&fake, Path::new("/usr/bin/env")), Some(fake));
        assert_eq!(
            shadowing_copy(Path::new("/usr/bin/env"), Path::new("/usr/bin/env")),
            None
        );
        let link = user.path().join("link");
        std::os::unix::fs::symlink("/usr/bin/env", &link).unwrap();
        assert_eq!(shadowing_copy(&link, Path::new("/usr/bin/env")), None);
    }

    #[test]
    fn windows_mount_detection() {
        assert!(is_windows_mount(Path::new("/mnt/c")));
        assert!(is_windows_mount(Path::new("/mnt/c/Program Files/nodejs/")));
        assert!(is_windows_mount(Path::new("/mnt/D/tools")));
        assert!(!is_windows_mount(Path::new("/mnt/data/bin")));
        assert!(!is_windows_mount(Path::new("/usr/bin")));
        assert!(!is_windows_mount(Path::new("mnt/c")));
    }

    #[test]
    fn finds_first_executable_and_skips_non_executable() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        make_file(a.path(), "tool", 0o644);
        make_file(b.path(), "tool", 0o755);
        let path = std::env::join_paths([a.path(), b.path()]).unwrap();
        assert_eq!(
            find("tool", &path, false, false),
            Some(b.path().join("tool"))
        );
        assert_eq!(find("missing", &path, false, false), None);
    }

    #[test]
    fn wsl_separates_windows_and_linux_dirs() {
        let linux = tempfile::tempdir().unwrap();
        let windows = tempfile::tempdir().unwrap();
        make_file(windows.path(), "npm", 0o755);
        make_file(windows.path(), "winget.exe", 0o755);
        make_file(linux.path(), "apt-get", 0o755);
        // Windows dir first on PATH, as WSL often arranges it.
        let path = std::env::join_paths([windows.path(), linux.path()]).unwrap();
        let is_win = |d: &Path| d == windows.path();

        // A Linux-side lookup ignores the Windows copy.
        assert_eq!(find_with("npm", &path, true, false, is_win), None);
        assert_eq!(
            find_with("apt-get", &path, true, false, is_win),
            Some(linux.path().join("apt-get"))
        );
        // A Windows-side lookup only looks in Windows dirs.
        assert_eq!(
            find_with("winget.exe", &path, true, true, is_win),
            Some(windows.path().join("winget.exe"))
        );
        assert_eq!(find_with("apt-get", &path, true, true, is_win), None);
        // Outside WSL the split does not apply.
        assert_eq!(
            find_with("npm", &path, false, false, is_win),
            Some(windows.path().join("npm"))
        );
    }
}
