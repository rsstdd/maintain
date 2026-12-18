//! Finds a manager's executable on PATH.
//!
//! WSL puts Windows directories (`/mnt/c/...`) on PATH, so a plain lookup can
//! pick up a Windows `npm` or `brew` shim. Inside WSL, Linux-side managers only
//! match outside `/mnt/<drive>/`, and Windows-side managers only inside it.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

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
