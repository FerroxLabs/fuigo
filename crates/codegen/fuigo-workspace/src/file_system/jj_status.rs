use std::fmt::Write;
use std::path::{Path, PathBuf};

use crate::file_system::FsError;

const JJ_LOG_TEMPLATE: &str = r#"separate("\n",
  "Change: " ++ change_id.shortest(8),
  "Commit: " ++ commit_id.shortest(8),
  if(description,
    "Description: " ++ description.first_line(),
    "Description: (no description set)"),
  if(bookmarks,
    "Bookmarks: " ++ bookmarks.join(", "),
    "")
)"#;

/// Compact jj status for the system prompt (~1k chars max).
pub async fn jj_status(working_directory: impl Into<PathBuf>) -> Result<String, FsError> {
    let cwd = working_directory.into();
    let max_chars = 1000;
    let mut out = String::with_capacity(max_chars);

    let log = run_jj(
        &cwd,
        &["log", "--no-graph", "-r", "@", "-T", JJ_LOG_TEMPLATE],
    )
    .await
    .ok_or_else(|| FsError::Other("not a jujutsu repository".into()))?;

    for line in log.lines().filter(|l| !l.is_empty()) {
        let _ = writeln!(out, "{line}");
    }

    match run_jj(&cwd, &["st"]).await {
        Some(st) if st.contains("The working copy is clean") || st.is_empty() => {
            let _ = writeln!(out, "\nWorking copy is clean");
        }
        Some(st) => {
            let _ = writeln!(out);
            let budget = max_chars - 50;
            for (i, line) in st.lines().enumerate() {
                if out.len() + line.len() + 1 > budget {
                    let remaining = st.lines().count() - i;
                    if remaining > 0 {
                        let _ = writeln!(out, "... and {remaining} more lines");
                    }
                    break;
                }
                let _ = writeln!(out, "{line}");
            }
        }
        None => {}
    }

    // The description and bookmarks are unbounded, so cap the whole snapshot.
    cap_len(&mut out, max_chars);
    Ok(out)
}

/// Cut `text` to at most `max` bytes, on a char boundary.
fn cap_len(text: &mut String, max: usize) {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
}

/// Run a jj command and return trimmed stdout, or `None` on failure.
/// A cancelled gather (a dropped, unconsumed prefetch) kills jj's whole process group, so its children can't run past the drop either.
async fn run_jj(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = fuigo_tty_utils::jj_command_in(cwd).ok()?;
    cmd.arg("--ignore-working-copy")
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let output = super::process::output_killing_group_on_drop(cmd)
        .await
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!stdout.is_empty()).then_some(stdout)
}

#[cfg(test)]
mod tests {
    use super::cap_len;

    #[test]
    fn a_long_snapshot_is_cut_on_a_char_boundary() {
        let mut short = "abc".to_string();
        cap_len(&mut short, 1000);
        assert_eq!(short, "abc");
        let mut long = format!("Description: {}", "é".repeat(2000));
        cap_len(&mut long, 1000);
        assert!(long.len() <= 1000);
        assert!(long.starts_with("Description: é"));
    }
}
