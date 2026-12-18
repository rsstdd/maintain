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
    fs::create_dir_all(dir).map_err(|e| LockError::Io(format!("{}: {e}", dir.display())))?;
    let path = dir.join("maintain.lock");
    for _ in 0..2 {
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                let _ = write!(f, "{pid}");
                return Ok(Lock { path });
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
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

/// Writes `record` and keeps only the newest `keep` runs.
pub fn save(dir: &Path, record: &RunRecord, keep: usize) -> Result<PathBuf, String> {
    let runs = runs_dir(dir);
    fs::create_dir_all(&runs).map_err(|e| format!("{}: {e}", runs.display()))?;
    // Fixed-width millisecond timestamps sort lexically by time.
    let path = runs.join(format!("run-{:013}.json", record.started.as_millisecond()));
    let json = serde_json::to_string_pretty(record).map_err(|e| e.to_string())?;
    fs::write(&path, json).map_err(|e| format!("{}: {e}", path.display()))?;

    let files = run_files(&runs);
    for old in files.iter().take(files.len().saturating_sub(keep.max(1))) {
        let _ = fs::remove_file(old);
    }
    Ok(path)
}

fn run_files(runs: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(runs)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("run-") && n.ends_with(".json"))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

/// Up to `n` most recent runs, newest first. Unreadable files are skipped.
pub fn recent(dir: &Path, n: usize) -> Vec<RunRecord> {
    run_files(&runs_dir(dir))
        .iter()
        .rev()
        .filter_map(|p| serde_json::from_str(&fs::read_to_string(p).ok()?).ok())
        .take(n)
        .collect()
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
        }
    }

    #[test]
    fn history_round_trip_and_prune() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..5 {
            save(dir.path(), &record(1_766_000_000_000 + i * 1000), 3).unwrap();
        }
        let runs = recent(dir.path(), 10);
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0], record(1_766_000_004_000));
        assert_eq!(runs[0].failed_tasks(), 1);
        assert_eq!(runs[0].warnings(), 1);
        assert_eq!(runs[0].duration_ms(), 1500);
        assert_eq!(recent(dir.path(), 1).len(), 1);
    }

    #[test]
    fn empty_history() {
        let dir = tempfile::tempdir().unwrap();
        assert!(recent(dir.path(), 5).is_empty());
    }
}
