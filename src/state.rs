//! Run lock and run history under `$XDG_STATE_HOME/maintain/`
//! (default `~/.local/state/maintain/`, on macOS too).

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::health::Finding;
use crate::runner::Report;

pub fn state_dir() -> Option<PathBuf> {
    dir_from(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

fn dir_from(xdg: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let base = match xdg.map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => PathBuf::from(home?).join(".local").join("state"),
    };
    Some(base.join("maintain"))
}

// ---------------------------------------------------------------- lock

#[derive(Debug)]
pub enum LockError {
    Running(u32),
    Io(String),
}

fn secure_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!(
            "{} must be a real directory, not a symlink",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let uid = crate::sys::uid()
            .and_then(|u| u.parse::<u32>().ok())
            .ok_or_else(|| "could not determine the current user id".to_string())?;
        if metadata.uid() != uid {
            return Err(format!(
                "{} is owned by uid {}, not the current user",
                path.display(),
                metadata.uid()
            ));
        }
        ensure_safe_parents(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let secured = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if secured.uid() != uid || secured.mode() & 0o7777 != 0o700 {
            return Err(format!(
                "{} cannot provide private directory permissions",
                path.display()
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        Err(format!(
            "{}: private state permissions cannot be verified on this OS",
            path.display()
        ))
    }
}

#[cfg(unix)]
fn ensure_safe_parents(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let resolved = fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    for parent in resolved.ancestors().skip(1) {
        let metadata = fs::metadata(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        let sticky = metadata.mode() & 0o1000 != 0;
        if metadata.mode() & 0o022 != 0 && !sticky {
            return Err(format!(
                "{} is writable by other users (uid {})",
                parent.display(),
                metadata.uid()
            ));
        }
    }
    Ok(())
}

fn secure_file(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!(
            "{} must be a regular file, not a symlink",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let uid = crate::sys::uid()
            .and_then(|u| u.parse::<u32>().ok())
            .ok_or_else(|| "could not determine the current user id".to_string())?;
        if metadata.uid() != uid {
            return Err(format!(
                "{} is owned by uid {}, not the current user",
                path.display(),
                metadata.uid()
            ));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let secured = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if secured.uid() != uid || secured.mode() & 0o7777 != 0o600 {
            return Err(format!(
                "{} cannot provide private file permissions",
                path.display()
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        Err(format!(
            "{}: private state permissions cannot be verified on this OS",
            path.display()
        ))
    }
}

#[cfg(unix)]
fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    if let Err(error) = secure_file(path) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            error,
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Held for the length of a run; removes the lock file when dropped.
#[derive(Debug)]
pub struct Lock {
    path: PathBuf,
}

impl Lock {
    pub fn acquire(dir: &Path) -> Result<Lock, LockError> {
        acquire_with(dir, std::process::id(), crate::sys::pid_alive)
    }
}

fn acquire_with(dir: &Path, pid: u32, alive: impl Fn(u32) -> bool) -> Result<Lock, LockError> {
    secure_dir(dir).map_err(LockError::Io)?;
    let path = dir.join("maintain.lock");
    for _ in 0..2 {
        match create_private_file(&path) {
            Ok(mut f) => {
                let _ = write!(f, "{pid}");
                return Ok(Lock { path });
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                secure_file(&path).map_err(LockError::Io)?;
                let holder = fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok());
                match holder {
                    Some(p) if p != pid && alive(p) => return Err(LockError::Running(p)),
                    // Stale (dead process or unreadable): take it over.
                    _ => {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
            Err(e) => return Err(LockError::Io(format!("{}: {e}", path.display()))),
        }
    }
    Err(LockError::Io(format!(
        "{}: could not take lock",
        path.display()
    )))
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

// ---------------------------------------------------------------- history

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub started: Timestamp,
    pub finished: Timestamp,
    pub platform: String,
    pub unattended: bool,
    pub dry_run: bool,
    pub tasks: Vec<Report>,
    pub findings: Vec<Finding>,
    pub exit_code: u8,
    /// The run's output log, when one was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<PathBuf>,
}

impl RunRecord {
    pub fn ok_tasks(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.skipped.is_none() && t.failed() == 0)
            .count()
    }

    pub fn failed_tasks(&self) -> usize {
        self.tasks.iter().filter(|t| t.is_problem()).count()
    }

    /// Packages added, removed or updated across the run's tasks.
    pub fn changed_packages(&self) -> usize {
        self.tasks
            .iter()
            .filter_map(|t| match &t.changes {
                Some(crate::inventory::TaskChanges::Recorded(c)) => Some(c.len()),
                _ => None,
            })
            .sum()
    }

    pub fn warnings(&self) -> usize {
        self.findings.iter().filter(|f| f.is_warn()).count()
    }

    pub fn duration_ms(&self) -> u64 {
        (self.finished.as_millisecond() - self.started.as_millisecond()).max(0) as u64
    }
}

fn runs_dir(dir: &Path) -> PathBuf {
    dir.join("runs")
}

fn run_stem(started: Timestamp) -> String {
    // Fixed-width millisecond timestamps sort lexically by time.
    format!("run-{:013}", started.as_millisecond())
}

/// Creates the private output log for the run that started at `started`,
/// next to where its record will be saved.
pub fn open_log(dir: &Path, started: Timestamp) -> Result<(fs::File, PathBuf), String> {
    secure_dir(dir)?;
    let runs = runs_dir(dir);
    secure_dir(&runs)?;
    let path = runs.join(format!("{}.log", run_stem(started)));
    let file = create_private_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((file, path))
}

/// Writes `record` and keeps only the newest `keep` runs.
pub fn save(dir: &Path, record: &RunRecord, keep: usize) -> Result<PathBuf, String> {
    secure_dir(dir)?;
    let runs = runs_dir(dir);
    secure_dir(&runs)?;
    let path = runs.join(format!("{}.json", run_stem(record.started)));
    let json = serde_json::to_string_pretty(record).map_err(|e| e.to_string())?;
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            secure_file(&path)?;
            fs::write(&path, json).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut file =
                create_private_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            file.write_all(json.as_bytes())
                .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }

    let files = run_files(&runs)?;
    for old in files.iter().take(files.len().saturating_sub(keep.max(1))) {
        let _ = fs::remove_file(old);
    }
    prune_logs(&runs);
    Ok(path)
}

/// Removes logs whose run record is gone (pruned, or a run that never saved).
fn prune_logs(runs: &Path) {
    let Ok(entries) = fs::read_dir(runs) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_log = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("run-") && n.ends_with(".log"));
        if is_log && !path.with_extension("json").exists() {
            let _ = fs::remove_file(&path);
        }
    }
}

fn run_files(runs: &Path) -> Result<Vec<PathBuf>, String> {
    secure_dir(runs)?;
    let mut files = Vec::new();
    for entry in fs::read_dir(runs).map_err(|e| format!("{}: {e}", runs.display()))? {
        let path = entry
            .map_err(|e| format!("{}: {e}", runs.display()))?
            .path();
        let is_run = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("run-") && n.ends_with(".json"));
        if is_run {
            secure_file(&path)?;
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Up to `n` most recent runs, newest first. Unreadable files are skipped.
pub fn recent(dir: &Path, n: usize) -> Result<Vec<RunRecord>, String> {
    match fs::symlink_metadata(dir) {
        Ok(_) => secure_dir(dir)?,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    let runs = runs_dir(dir);
    match fs::symlink_metadata(&runs) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", runs.display())),
    }
    Ok(run_files(&runs)?
        .iter()
        .rev()
        .filter_map(|p| serde_json::from_str(&fs::read_to_string(p).ok()?).ok())
        .take(n)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::{Finding, Level};

    #[test]
    fn state_path() {
        assert_eq!(
            dir_from(Some("/s".into()), Some("/h".into())).unwrap(),
            PathBuf::from("/s/maintain")
        );
        assert_eq!(
            dir_from(None, Some("/h".into())).unwrap(),
            PathBuf::from("/h/.local/state/maintain")
        );
    }

    #[test]
    fn lock_blocks_live_and_replaces_stale() {
        let dir = tempfile::tempdir().unwrap();
        let held = acquire_with(dir.path(), 100, |_| true).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(dir.path().join("maintain.lock"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(matches!(
            acquire_with(dir.path(), 200, |_| true),
            Err(LockError::Running(100))
        ));
        // Holder died without cleaning up.
        std::mem::forget(held);
        let taken = acquire_with(dir.path(), 200, |_| false).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("maintain.lock")).unwrap(),
            "200"
        );
        drop(taken);
        assert!(!dir.path().join("maintain.lock").exists());
    }

    fn record(ms: i64) -> RunRecord {
        RunRecord {
            started: Timestamp::from_millisecond(ms).unwrap(),
            finished: Timestamp::from_millisecond(ms + 1500).unwrap(),
            platform: "Linux (ubuntu)".into(),
            unattended: true,
            dry_run: false,
            tasks: vec![Report::skipped(
                "apt",
                crate::managers::Group::Updates,
                "sudo",
            )],
            findings: vec![Finding {
                level: Level::Warn,
                check: "disk".into(),
                message: "/ is 97% full".into(),
            }],
            exit_code: 1,
            log: None,
        }
    }

    #[test]
    fn history_round_trip_and_prune() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            save(dir.path(), &record(1_766_000_000_000 + i * 1000), 3).unwrap();
        }
        let runs = recent(dir.path(), 10).unwrap();
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0], record(1_766_000_004_000));
        assert_eq!(runs[0].failed_tasks(), 1);
        assert_eq!(runs[0].warnings(), 1);
        assert_eq!(runs[0].duration_ms(), 1500);
        assert_eq!(recent(dir.path(), 1).unwrap().len(), 1);
    }

    #[test]
    fn empty_history() {
        let dir = tempfile::tempdir().unwrap();
        assert!(recent(dir.path(), 5).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn state_paths_are_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        save(dir.path(), &record(1_766_000_000_000), 3).unwrap();

        let runs = dir.path().join("runs");
        let file = run_files(&runs).unwrap().remove(0);
        assert_eq!(
            fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&runs).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn state_paths_reject_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        let linked_state = dir.path().join("linked-state");
        std::os::unix::fs::symlink(&target, &linked_state).unwrap();
        assert!(recent(&linked_state, 1).unwrap_err().contains("symlink"));

        let runs = dir.path().join("runs");
        fs::create_dir(&runs).unwrap();
        let linked_record = runs.join("run-0000000000001.json");
        let target_record = dir.path().join("record.json");
        fs::write(&target_record, "{}").unwrap();
        std::os::unix::fs::symlink(&target_record, &linked_record).unwrap();
        assert!(recent(dir.path(), 1).unwrap_err().contains("symlink"));

        let linked_runs_state = dir.path().join("linked-runs-state");
        fs::create_dir(&linked_runs_state).unwrap();
        std::os::unix::fs::symlink(&target, linked_runs_state.join("runs")).unwrap();
        assert!(
            recent(&linked_runs_state, 1)
                .unwrap_err()
                .contains("symlink")
        );

        let lock_dir = dir.path().join("lock-state");
        fs::create_dir(&lock_dir).unwrap();
        let lock_target = dir.path().join("lock-target");
        fs::write(&lock_target, "123").unwrap();
        std::os::unix::fs::symlink(&lock_target, lock_dir.join("maintain.lock")).unwrap();
        assert!(matches!(
            acquire_with(&lock_dir, 456, |_| false),
            Err(LockError::Io(error)) if error.contains("symlink")
        ));

        let save_dir = dir.path().join("save-state");
        fs::create_dir(&save_dir).unwrap();
        let save_runs = save_dir.join("runs");
        fs::create_dir(&save_runs).unwrap();
        let save_target = dir.path().join("save-target");
        fs::write(&save_target, "untouched").unwrap();
        let record_path = save_runs.join("run-1766000000000.json");
        std::os::unix::fs::symlink(&save_target, &record_path).unwrap();
        assert!(
            save(&save_dir, &record(1_766_000_000_000), 3)
                .unwrap_err()
                .contains("symlink")
        );
        assert_eq!(fs::read_to_string(save_target).unwrap(), "untouched");
    }

    #[test]
    fn records_from_before_changes_and_logs_still_load() {
        let json = r#"{"started":"2026-12-20T09:34:01Z","finished":"2026-12-20T09:35:45Z",
            "platform":"Linux (ubuntu)","unattended":true,"dry_run":false,
            "tasks":[{"name":"apt","group":"updates","steps":[{"command":"apt update","ok":true,"ms":5}]}],
            "findings":[],"exit_code":0}"#;
        let r: RunRecord = serde_json::from_str(json).unwrap();
        assert_eq!(r.log, None);
        assert_eq!(r.tasks[0].changes, None);
        assert_eq!(r.changed_packages(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn logs_are_private_and_pruned_with_their_runs() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut logs = Vec::new();
        for i in 0..4 {
            let r = record(1_766_000_000_000 + i * 1000);
            let (mut f, path) = open_log(dir.path(), r.started).unwrap();
            writeln!(f, "output {i}").unwrap();
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                path.file_name().unwrap(),
                &*format!("run-{:013}.log", r.started.as_millisecond())
            );
            logs.push(path);
            save(dir.path(), &r, 2).unwrap();
        }
        assert!(
            !logs[0].exists() && !logs[1].exists(),
            "pruned with their records"
        );
        assert!(logs[2].exists() && logs[3].exists());
        // A log whose run never saved (a crash) goes at the next save.
        let (_, orphan) = open_log(
            dir.path(),
            Timestamp::from_millisecond(1_765_000_000_000).unwrap(),
        )
        .unwrap();
        save(dir.path(), &record(1_766_000_009_000), 2).unwrap();
        assert!(!orphan.exists());
        // A log is never silently reused.
        assert!(open_log(dir.path(), record(1_766_000_003_000).started).is_err());
    }
}
