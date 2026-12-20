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
    let changed = record.changed_packages();
    if changed > 0 {
        parts.push(format!(
            "{changed} package{} changed",
            if changed == 1 { "" } else { "s" }
        ));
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
    let powershell = crate::sys::win(crate::sys::POWERSHELL);
    let (program, args): (&str, Vec<String>) = if p.wsl {
        (
            powershell.as_str(),
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                toast_script(title, body),
            ],
        )
    } else {
        match p.os {
            Os::Mac => ("osascript", osascript_args(title, body)),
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

/// The text goes in as script arguments, never into the script itself.
fn osascript_args(title: &str, body: &str) -> Vec<String> {
    [
        "-e",
        "on run argv",
        "-e",
        "display notification (item 1 of argv) with title (item 2 of argv)",
        "-e",
        "end run",
        body,
        title,
    ]
    .map(String::from)
    .to_vec()
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A PowerShell expression for `s` that can't break out of its string: the
/// text is base64, whose alphabet has no quotes of any kind. (PowerShell also
/// treats curly quotes as string delimiters, so escaping `'` isn't enough.)
fn ps_text(s: &str) -> String {
    format!(
        "[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}'))",
        base64(s.as_bytes())
    )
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
        ps_text(title),
        ps_text(body)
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
                    deferred: false,
                    changes: None,
                },
                Report {
                    name: "snap".into(),
                    group: Group::Updates,
                    steps: vec![step(!failed)],
                    skipped: None,
                    deferred: false,
                    changes: None,
                },
            ],
            findings: (0..warnings)
                .map(|i| Finding::warn("disk", format!("warning {i}")))
                .collect(),
            exit_code: 0,
            log: None,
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
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("’".as_bytes()), "4oCZ");

        // Quotes of every kind in the text never reach the script as text.
        let evil = "x’; New-Item $env:TEMP\\pwned; ’ 'y' \"z\"";
        let script = toast_script("title’", evil);
        assert!(!script.contains("pwned") && !script.contains('’'));
        assert!(script.contains(&base64(evil.as_bytes())));

        let args = osascript_args("t", evil);
        assert_eq!(args.last().map(String::as_str), Some("t"));
        assert_eq!(args[args.len() - 2], evil);
        assert!(args[..args.len() - 2].iter().all(|a| !a.contains("pwned")));
    }

    /// Shows a real notification whose text tries to inject a command.
    /// Run with `cargo test live_notification -- --ignored` and check that no
    /// `maintain-pwned` file appears in the Windows temp folder (on WSL).
    #[test]
    #[ignore]
    fn live_notification() {
        let p = crate::platform::Platform::detect();
        let evil = "test ’; New-Item -Path $env:TEMP -Name maintain-pwned; ’ 'and' \"this\"";
        send(&p, "maintain test ’;‘", evil).unwrap();
    }

    #[test]
    fn body_counts_changed_packages() {
        use crate::inventory::{Changes, Pkg, TaskChanges, Update};
        let mut r = record(false, 0);
        assert!(!body(&r).contains("changed"));
        r.tasks[0].changes = Some(TaskChanges::Recorded(Changes {
            updated: vec![Update {
                name: "openssl".into(),
                from: "1".into(),
                to: "2".into(),
            }],
            added: vec![Pkg {
                name: "linux-image".into(),
                version: "6.8".into(),
            }],
            removed: Vec::new(),
        }));
        r.tasks[1].changes = Some(TaskChanges::Unavailable("snap down".into()));
        assert_eq!(body(&r), "2 ok; 2 packages changed");
    }
}
