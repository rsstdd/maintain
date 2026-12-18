//! Desktop notifications: macOS (osascript), Linux (notify-send), WSL (Windows toast).

use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::platform::{Os, Platform};
use crate::state::RunRecord;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Always,
    Failure,
    Never,
}

/// `failure` means a failed or skipped task, or a health warning.
pub fn should_notify(mode: Mode, record: &RunRecord) -> bool {
    match mode {
        Mode::Always => true,
        Mode::Never => false,
        Mode::Failure => record.failed_tasks() > 0 || record.warnings() > 0,
    }
}

pub fn title(record: &RunRecord) -> String {
    if record.failed_tasks() > 0 {
        format!("maintain: {} task(s) failed", record.failed_tasks())
    } else if record.warnings() > 0 {
        "maintain: needs attention".into()
    } else {
        "maintain: all up to date".into()
    }
}

pub fn body(record: &RunRecord) -> String {
    let mut parts = vec![format!("{} ok", record.ok_tasks())];
    let failed: Vec<&str> = record
        .tasks
        .iter()
        .filter(|t| t.is_problem())
        .map(|t| t.name.as_str())
        .collect();
    if !failed.is_empty() {
        parts.push(format!("failed: {}", failed.join(", ")));
    }
    let mut out = parts.join("; ");
    for f in record.findings.iter().filter(|f| f.is_warn()).take(2) {
        out.push_str(&format!("\n{}", f.message));
    }
    if record.warnings() > 2 {
        out.push_str(&format!(
            "\n…and {} more (`maintain last`)",
            record.warnings() - 2
        ));
    }
    out
}

pub fn send(p: &Platform, title: &str, body: &str) -> Result<(), String> {
    let (program, args): (&str, Vec<String>) = if p.wsl {
        (
            "powershell.exe",
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                toast_script(title, body),
            ],
        )
    } else {
        match p.os {
            Os::Mac => (
                "osascript",
                vec![
                    "-e".into(),
                    format!(
                        "display notification {} with title {}",
                        applescript_str(body),
                        applescript_str(title)
                    ),
                ],
            ),
            Os::Linux => (
                "notify-send",
                vec!["--app-name=maintain".into(), title.into(), body.into()],
            ),
            Os::Other => return Err("notifications are not supported on this OS".into()),
        }
    };
    let status = Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("{program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}"))
    }
}

fn applescript_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn ps_str(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// A Windows toast using built-in WinRT types (no PowerShell modules needed),
/// shown under PowerShell's app id so Windows accepts it.
fn toast_script(title: &str, body: &str) -> String {
    format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
         $x = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02); \
         $t = $x.GetElementsByTagName('text'); \
         $t.Item(0).AppendChild($x.CreateTextNode({})) > $null; \
         $t.Item(1).AppendChild($x.CreateTextNode({})) > $null; \
         $id = '{{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}}\\WindowsPowerShell\\v1.0\\powershell.exe'; \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($id).Show([Windows.UI.Notifications.ToastNotification]::new($x))",
        ps_str(title),
        ps_str(body)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::health::Finding;
    use crate::managers::Group;
    use crate::runner::{Report, StepRecord};
    use jiff::Timestamp;

    fn record(failed: bool, warnings: usize) -> RunRecord {
        let step = |ok| StepRecord {
            command: "x".into(),
            ok,
            ms: 1,
            error: None,
        };
        RunRecord {
            started: Timestamp::UNIX_EPOCH,
            finished: Timestamp::UNIX_EPOCH,
            platform: "p".into(),
            unattended: true,
            dry_run: false,
            tasks: vec![
                Report {
                    name: "apt".into(),
                    group: Group::Updates,
                    steps: vec![step(true)],
                    skipped: None,
                },
                Report {
                    name: "snap".into(),
                    group: Group::Updates,
                    steps: vec![step(!failed)],
                    skipped: None,
                },
            ],
            findings: (0..warnings)
                .map(|i| Finding::warn("disk", format!("warning {i}")))
                .collect(),
            exit_code: 0,
        }
    }

    #[test]
    fn modes() {
        let clean = record(false, 0);
        assert!(!should_notify(Mode::Failure, &clean));
        assert!(should_notify(Mode::Always, &clean));
        assert!(should_notify(Mode::Failure, &record(true, 0)));
        assert!(should_notify(Mode::Failure, &record(false, 1)));
        assert!(!should_notify(Mode::Never, &record(true, 1)));
    }

    #[test]
    fn text() {
        assert_eq!(title(&record(false, 0)), "maintain: all up to date");
        assert_eq!(title(&record(true, 0)), "maintain: 1 task(s) failed");
        assert_eq!(body(&record(true, 0)), "1 ok; failed: snap");
        assert_eq!(
            body(&record(false, 3)),
            "2 ok\nwarning 0\nwarning 1\n…and 1 more (`maintain last`)"
        );
    }

    #[test]
    fn escaping() {
        assert_eq!(applescript_str(r#"a "b" \c"#), r#""a \"b\" \\c""#);
        assert_eq!(ps_str("it's"), "'it''s'");
        assert!(toast_script("t", "b").contains("CreateTextNode('t')"));
    }
}
