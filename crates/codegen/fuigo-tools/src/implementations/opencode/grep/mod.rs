//! `grep` tool — OpenCode namespace.
//!
//! Shells out to the ripgrep (`rg`) binary, parses the output, sorts
//! matches by file modification time (most recent first), caps at 100
//! results, truncates long lines, and formats as grouped output.

use std::collections::HashMap;
use std::process::Stdio;

use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::implementations::fuigo_build::grep::ripgrep::rg_path;
use crate::types::output::{GrepFileMatch, GrepLineMatch, GrepSearchOutput};
use crate::types::requirements::{Expr, ToolRequirement};
#[allow(unused_imports)]
use crate::types::resources::{Cwd, SharedResources};
use crate::types::tool::{ToolKind, ToolNamespace};

// ───────────────────────────────────────────────────────────────────────────
// Constants
// ───────────────────────────────────────────────────────────────────────────

const RESULT_LIMIT: usize = 100;
const MAX_LINE_LENGTH: usize = 2000;
/// Most bytes read from ripgrep's stdout; past it ripgrep is stopped and the count is a lower bound.
const MAX_STDOUT_BYTES: usize = 5_000_000;
/// Most bytes kept from ripgrep's stderr.
const MAX_STDERR_BYTES: u64 = 1_000_000;

/// Read ripgrep's stdout (up to `cap` bytes, cut back to the last whole line if there is one) and stderr at the same
/// time. Reading one to the end before the other would leave ripgrep blocked on the full pipe of the other. When stdout passes `cap` ripgrep
/// is killed, so neither read waits on it. Returns `(stdout, stderr, capped)`.
async fn read_rg_output(child: &mut tokio::process::Child, cap: usize) -> (Vec<u8>, Vec<u8>, bool) {
    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let (out_pipe, err_pipe) = (child.stdout.take(), child.stderr.take());
    let mut capped = false;
    tokio::join!(
        async {
            if let Some(pipe) = out_pipe {
                let _ = pipe.take(cap as u64 + 1).read_to_end(&mut stdout_buf).await;
                if stdout_buf.len() > cap {
                    capped = true;
                    let _ = child.start_kill();
                    let whole = stdout_buf
                        .iter()
                        .rposition(|&b| b == b'\n')
                        .map_or(cap, |i| i + 1);
                    stdout_buf.truncate(whole);
                }
            }
        },
        async {
            if let Some(mut pipe) = err_pipe {
                let _ = (&mut pipe)
                    .take(MAX_STDERR_BYTES)
                    .read_to_end(&mut stderr_buf)
                    .await;
                // The rest is drained unread, so ripgrep never blocks on stderr.
                let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
            }
        },
    );
    (stdout_buf, stderr_buf, capped)
}

// ───────────────────────────────────────────────────────────────────────────
// Description
// ───────────────────────────────────────────────────────────────────────────

const DESCRIPTION: &str = r#"A powerful search tool built on ripgrep

Usage:
- Prefer ${{ tools.by_kind.search }} for exact symbol/string searches. Whenever possible, use this instead of terminal grep/rg. This tool is faster and respects .gitignore
- Supports full regex syntax, e.g. `log.*Error`, `function\s+\w+`. Ensure you escape special chars to get exact matches, e.g. `functionCall\(`
- Avoid overly broad glob patterns (e.g., '--glob *') as they bypass .gitignore rules and may be slow
- The ${{ params.search.pattern }} field is a raw regex string: do NOT wrap it in quotes or add trailing quote characters unnecessarily
- Only use '${{ params.search.include }}' when certain of the file type needed. Note: import paths may not match source file types (.js vs .ts)
- Results are capped for responsiveness; truncated results show "at least" counts.
- Filter files by pattern with the ${{ params.search.include }} parameter (e.g. "*.js", "*.{ts,tsx}")
- Returns file paths and line numbers with at least one match sorted by modification time
- Use this tool when you need to find files containing specific patterns"#;

// ───────────────────────────────────────────────────────────────────────────
// Input
// ───────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct GrepInput {
    /// The regex pattern to search for.
    pub pattern: String,

    /// Directory to search in. Defaults to the current working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,

    /// File glob filter (e.g. "*.ts").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<String>,
}

// ───────────────────────────────────────────────────────────────────────────
// ToolInput conversions (via Dynamic variant)
// ───────────────────────────────────────────────────────────────────────────

impl TryFrom<crate::types::tool_io::ToolInput> for GrepInput {
    type Error = String;
    fn try_from(value: crate::types::tool_io::ToolInput) -> Result<Self, Self::Error> {
        match value {
            crate::types::tool_io::ToolInput::Dynamic(v) => {
                serde_json::from_value(v).map_err(|e| format!("GrepInput: {e}"))
            }
            _ => Err("expected Dynamic variant for GrepInput".into()),
        }
    }
}

impl From<GrepInput> for crate::types::tool_io::ToolInput {
    fn from(value: GrepInput) -> Self {
        crate::types::tool_io::ToolInput::Dynamic(
            serde_json::to_value(value).expect("GrepInput serializes to JSON"),
        )
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Tool implementation
// ───────────────────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct GrepTool;

// ─── Tests ──────────────────────────────────────────────────────────

impl crate::types::tool_metadata::ToolMetadata for GrepTool {
    fn lock_path_param(&self) -> Option<&'static str> {
        Some("path")
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Search
    }

    fn tool_namespace(&self) -> ToolNamespace {
        ToolNamespace::OpenCode
    }

    fn description_template(&self) -> &str {
        DESCRIPTION
    }

    fn requires_expr(&self) -> Expr<ToolRequirement> {
        Expr::True
    }
}

impl fuigo_tool_runtime::Tool for GrepTool {
    type Args = GrepInput;
    type Output = GrepSearchOutput;

    fn id(&self) -> fuigo_tool_protocol::ToolId {
        fuigo_tool_protocol::ToolId::new("grep").expect("valid tool id")
    }

    fn description(
        &self,
        _ctx: &::fuigo_tool_runtime::ListToolsContext,
    ) -> fuigo_tool_types::ToolDescription {
        fuigo_tool_types::ToolDescription::new(
            "grep",
            crate::types::tool_metadata::ToolMetadata::sanitized_description_template(self),
        )
    }

    fn capabilities(&self) -> fuigo_tool_protocol::ToolCapabilities {
        fuigo_tool_protocol::ToolCapabilities {
            is_read_only: true,
            tool_scope: Some(fuigo_tool_protocol::ToolScope::Read),
            ..Default::default()
        }
    }

    #[tracing::instrument(name = "tool.opencode.grep", skip_all)]
    async fn run(
        &self,
        ctx: fuigo_tool_runtime::ToolCallContext,
        input: GrepInput,
    ) -> Result<GrepSearchOutput, fuigo_tool_runtime::ToolError> {
        use crate::types::tool_metadata::shared_resources;
        let resources = shared_resources(&ctx)?;

        let cwd = crate::types::tool_metadata::resolve_cwd(&ctx, &resources).await?;

        // The read-rule filter below is built against this cwd (a copy: the base code below consumes `cwd`).
        let search_cwd = cwd.clone();

        // Resolve search path.
        let search_path = match &input.path {
            Some(p) if !p.is_empty() => {
                let candidate = std::path::Path::new(p);
                if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    cwd.join(candidate)
                }
            }
            _ => cwd,
        };

        // P166 Grok r5 MEDIUM 3 sweep: ripgrep searches a path it is given even when that path is gitignored, so an
        // ignored search path (logical or physical) is refused like `read_file` refuses it.
        if let Some(path) = input.path.as_deref().filter(|path| !path.is_empty())
            && crate::implementations::fuigo_build::read_file::tool_path_refused_by_gitignore(
                &resources,
                &search_path,
                false,
            )
            .await
        {
            return Ok(GrepSearchOutput {
                stdout: format!("Error: {path} is ignored by .gitignore and cannot be searched.")
                    .into_bytes(),
                stderr: Vec::new(),
                exit_code: 2,
                match_count: 0,
                file_matches: Vec::new(),
            });
        }

        // Build rg command.
        let rg_exec = rg_path()?;
        let mut cmd = Command::new(rg_exec);
        cmd.args([
            "--no-config",
            "-n",
            "-H",
            "--hidden",
            "--no-messages",
            "--field-match-separator=|",
            "--regexp",
        ]);
        cmd.arg(&input.pattern);

        if let Some(ref include) = input.include
            && !include.is_empty()
        {
            cmd.arg("--glob").arg(include);
        }
        // Managed Read-deny globs become excludes, after the caller's include so they win (as in the fuigo-build grep).
        let (deny_read_globs, env_policy) = {
            let res = resources.lock().await;
            (
                crate::types::resources::deny_read_globs_for_call(&ctx, &res),
                res.get::<crate::types::resources::SearchEnvPolicy>()
                    .map(|p| p.0.clone()),
            )
        };
        // P198: ripgrep reads an explicit file despite an exclude, so a denied search path is refused before it runs.
        if input.path.as_deref().is_some_and(|p| !p.is_empty())
            && crate::util::read_deny::explicit_search_path_denied(
                &search_cwd,
                &deny_read_globs,
                &search_path,
            )
            .await
        {
            return Ok(GrepSearchOutput {
                stdout: format!(
                    "Error: {} is excluded by a read rule and cannot be searched.",
                    search_path.display()
                )
                .into_bytes(),
                stderr: Vec::new(),
                exit_code: 2,
                match_count: 0,
                file_matches: Vec::new(),
            });
        }
        // P198 round 3: no excludes. With rules, ripgrep prints `--null` records and every denied file is dropped
        // below (one matcher: the policy's). Cost: ripgrep still reads denied files.
        let mut result_filter = crate::util::rg_json::RgJsonStream::new(
            crate::util::rg_json::RgJsonMode::Pipe,
            crate::util::read_deny::ResultFilter::new(&search_cwd, &search_path, &deny_read_globs),
        );
        // The gate, evaluated once: a read rule applies (the deny list is non-empty) and the search path is a directory.
        // An explicit FILE is searched by the text form (a denied one was refused above), so its binary-file notice and
        // every other byte are ripgrep's own.
        let filtering = result_filter.is_active() && !search_path.is_file();
        if filtering {
            cmd.arg("--json");
        } else {
            for deny in &deny_read_globs {
                cmd.arg("--glob").arg(format!("!{deny}"));
            }
        }

        cmd.arg(search_path.to_string_lossy().as_ref());
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        crate::util::detach_search_command(&mut cmd, env_policy.as_ref());

        // Spawn.
        #[allow(clippy::disallowed_methods)] // search helper, waited on below
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                // P19. Same defect as the fuigo_build implementation, which shares
                // `rg_path` with this one: a spawn failure was reported as a successful
                // search with no matches. See receipt R006.
                return Err(fuigo_tool_runtime::ToolError::new(
                    fuigo_tool_runtime::ToolErrorKind::Execution,
                    format!("ripgrep could not be started, so the search did not run: {e}"),
                ));
            }
        };

        let (mut stdout_buf, mut stderr_buf, stdout_capped) =
            read_rg_output(&mut child, MAX_STDOUT_BYTES).await;

        if filtering {
            let mut kept = result_filter.feed(&stdout_buf);
            kept.extend(result_filter.finish());
            stdout_buf = kept;
        }

        let status = child.wait().await.ok();
        let exit_code = status.and_then(|s| s.code()).unwrap_or(-1);

        // Read rules only (P198 round 4, Part G): ripgrep's stderr names files and is never returned, EXCEPT its OWN
        // pattern or flag error (`is_own_error`: exit 2, empty stdout, regex/flag diagnostic), which names no file and is
        // returned as without rules. No allowed output at all is "No files found" whatever the exit code.
        if filtering {
            let nothing = String::from_utf8_lossy(&stdout_buf).trim().is_empty();
            if !crate::util::rg_json::is_own_error(exit_code, nothing, &stderr_buf) {
                stderr_buf.clear();
            }
            if nothing {
                return Ok(GrepSearchOutput {
                    stdout: "No files found".to_string().into_bytes(),
                    stderr: stderr_buf,
                    exit_code,
                    match_count: 0,
                    file_matches: Vec::new(),
                });
            }
        }

        // Exit code 1 = no matches, exit code 2 with no output = errors only.
        let stdout_str = String::from_utf8_lossy(&stdout_buf);
        if exit_code == 1 || (exit_code == 2 && stdout_str.trim().is_empty()) {
            let formatted = "No files found".to_string();
            return Ok(GrepSearchOutput {
                stdout: formatted.into_bytes(),
                stderr: stderr_buf,
                exit_code,
                match_count: 0,
                file_matches: Vec::new(),
            });
        }

        // ── Parse ripgrep output (format: filepath|linenum|linetext) ────
        struct RawMatch {
            path: String,
            line_num: usize,
            line_text: String,
            mtime_ms: u64,
        }

        let mut matches: Vec<RawMatch> = Vec::new();
        let mut total_matches = 0usize;
        let mut mtime_cache: HashMap<String, u64> = HashMap::new();
        // Most recent first. The sort is stable, so trimming to the newest RESULT_LIMIT as the list grows keeps exactly
        // the matches one sort of every match would show, in the same order.
        let keep_newest = |matches: &mut Vec<RawMatch>| {
            matches.sort_by_key(|b| std::cmp::Reverse(b.mtime_ms));
            matches.truncate(RESULT_LIMIT);
        };

        for line in stdout_str.lines() {
            if line.is_empty() {
                continue;
            }
            // Split on first two `|` separators.
            let mut parts = line.splitn(3, '|');
            let file_path = match parts.next() {
                Some(p) => p,
                None => continue,
            };
            let line_num_str = match parts.next() {
                Some(n) => n,
                None => continue,
            };
            let line_text = parts.next().unwrap_or("");
            let line_num = match line_num_str.parse::<usize>() {
                Ok(n) => n,
                Err(_) => continue,
            };

            // Cache mtime per file.
            let mtime_ms = if let Some(&cached) = mtime_cache.get(file_path) {
                cached
            } else {
                let mtime = tokio::fs::metadata(file_path)
                    .await
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                mtime_cache.insert(file_path.to_string(), mtime);
                mtime
            };

            matches.push(RawMatch {
                path: file_path.to_string(),
                line_num,
                line_text: line_text.to_string(),
                mtime_ms,
            });
            total_matches += 1;
            if matches.len() >= 2 * RESULT_LIMIT {
                keep_newest(&mut matches);
            }
        }
        keep_newest(&mut matches);

        let truncated = stdout_capped || total_matches > RESULT_LIMIT;
        // Past the stdout cap ripgrep was stopped, so the count is only what was read.
        let total_label = if stdout_capped {
            format!("at least {total_matches}")
        } else {
            total_matches.to_string()
        };
        let final_matches = &matches[..];

        if final_matches.is_empty() {
            let formatted = "No files found".to_string();
            return Ok(GrepSearchOutput {
                stdout: formatted.into_bytes(),
                stderr: stderr_buf,
                exit_code,
                match_count: 0,
                file_matches: Vec::new(),
            });
        }

        // ── Format output grouped by file ───────────────────────────────
        let mut output_lines: Vec<String> = Vec::new();
        if truncated {
            output_lines.push(format!(
                "Found {total_label} matches (showing first {})",
                final_matches.len()
            ));
        } else {
            output_lines.push(format!("Found {total_matches} matches"));
        }

        // Build file_matches for structured output + formatted text.
        let mut file_matches: Vec<GrepFileMatch> = Vec::new();
        let mut current_path = String::new();
        let mut current_file_match_lines: Vec<GrepLineMatch> = Vec::new();

        for m in final_matches {
            if m.path != current_path {
                if !current_path.is_empty() {
                    file_matches.push(GrepFileMatch {
                        path: current_path.clone(),
                        matches: std::mem::take(&mut current_file_match_lines),
                    });
                    output_lines.push(String::new()); // blank line between files
                }
                current_path = m.path.clone();
                output_lines.push(format!("{}:", m.path));
            }
            let display_text = if m.line_text.len() > MAX_LINE_LENGTH {
                format!(
                    "{}...",
                    &m.line_text[..m.line_text.floor_char_boundary(MAX_LINE_LENGTH)]
                )
            } else {
                m.line_text.clone()
            };
            output_lines.push(format!("  Line {}: {}", m.line_num, display_text));
            current_file_match_lines.push(GrepLineMatch {
                line_number: m.line_num,
                content: m.line_text.clone(),
            });
        }
        // Flush last file.
        if !current_path.is_empty() {
            file_matches.push(GrepFileMatch {
                path: current_path,
                matches: current_file_match_lines,
            });
        }

        if truncated {
            output_lines.push(String::new());
            output_lines.push(format!(
                "(Results truncated: showing {} of {total_label} matches. Consider using a more specific path or pattern.)",
                final_matches.len()
            ));
        }

        if exit_code == 2 {
            output_lines.push(String::new());
            output_lines.push("(Some paths were inaccessible and skipped)".to_string());
        }

        let formatted = output_lines.join("\n");

        Ok(GrepSearchOutput {
            stdout: formatted.into_bytes(),
            stderr: stderr_buf,
            exit_code: 0, // normalized — we have results
            match_count: total_matches,
            file_matches,
        })
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {

    /// P198 part G reopened: the `path|line|text` form this tool parses, for interleaved records of two files.
    #[test]
    fn interleaved_json_records_render_pipe_lines_for_each_allowed_file_once() {
        let f = crate::util::rg_json_tests::fx();
        let out = crate::util::rg_json_tests::run(
            &f,
            crate::util::rg_json::RgJsonMode::Pipe,
            &crate::util::rg_json_tests::interleaved_allowed(),
        );
        let mut got: Vec<(&str, &str, &str)> = out
            .lines()
            .map(|l| {
                let mut p = l.splitn(3, '|');
                (p.next().unwrap(), p.next().unwrap(), p.next().unwrap())
            })
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("src/a.rs", "1", "A1"),
                ("src/a.rs", "2", "A2"),
                ("src/b.rs", "5", "B5")
            ]
        );
        let out = crate::util::rg_json_tests::run(
            &f,
            crate::util::rg_json::RgJsonMode::Pipe,
            &crate::util::rg_json_tests::interleaved_with_denied(),
        );
        assert_eq!(out.lines().count(), 2, "{out:?}");
        assert!(out.lines().all(|l| l.starts_with("src/a.rs|")), "{out:?}");
    }
    use super::*;
    use crate::types::tool_metadata::test_ctx;

    use crate::types::resources::Resources;
    use tempfile::TempDir;

    /// Build a `Resources` bag with only `Cwd` inserted.
    fn test_resources(cwd: &std::path::Path) -> Resources {
        let mut resources = Resources::new();
        resources.insert(Cwd(cwd.to_path_buf()));
        resources
    }

    // ── tool_metadata ────────────────────────────────────────────────

    #[test]
    fn tool_metadata() {
        use crate::types::tool_metadata::ToolMetadata;
        let tool = GrepTool;
        assert_eq!(fuigo_tool_runtime::Tool::id(&tool).as_str(), "grep");
        assert_eq!(tool.kind(), ToolKind::Search);
        assert!(
            matches!(tool.tool_namespace(), ToolNamespace::OpenCode),
            "expected OpenCode namespace"
        );
    }

    // ── serde_roundtrip ──────────────────────────────────────────────

    #[test]
    fn serde_roundtrip() {
        let input = GrepInput {
            pattern: "foo.*bar".to_string(),
            path: Some("/tmp/dir".to_string()),
            include: Some("*.rs".to_string()),
        };
        let json = serde_json::to_value(&input).unwrap();
        let back: GrepInput = serde_json::from_value(json).unwrap();
        assert_eq!(back.pattern, "foo.*bar");
        assert_eq!(back.path.as_deref(), Some("/tmp/dir"));
        assert_eq!(back.include.as_deref(), Some("*.rs"));

        // Minimal input — only pattern, optional fields absent.
        let minimal = serde_json::json!({ "pattern": "hello" });
        let parsed: GrepInput = serde_json::from_value(minimal).unwrap();
        assert_eq!(parsed.pattern, "hello");
        assert!(parsed.path.is_none());
        assert!(parsed.include.is_none());
    }

    // ── basic_match ──────────────────────────────────────────────────

    #[tokio::test]
    async fn basic_match() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "hello world\ngoodbye world\n").unwrap();
        std::fs::write(tmp.path().join("b.txt"), "no match here\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "hello".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("Found 1 matches"), "header missing: {text}");
        assert!(text.contains("a.txt:"), "file header missing: {text}");
        assert!(
            text.contains("Line 1: hello world"),
            "line format wrong: {text}"
        );
        assert!(!text.contains("b.txt"), "non-matching file listed: {text}");
        assert_eq!(output.match_count, 1);
        assert_eq!(output.exit_code, 0);
    }

    // ── no_matches ───────────────────────────────────────────────────

    #[tokio::test]
    async fn no_matches() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "hello world\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "zzz_nonexistent_zzz".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("No files found"),
            "expected 'No files found': {text}"
        );
        assert_eq!(output.match_count, 0);
        assert!(output.file_matches.is_empty());
    }

    // ── multiple_files_grouped ───────────────────────────────────────

    #[tokio::test]
    async fn multiple_files_grouped() {
        let tmp = TempDir::new().unwrap();
        // Create two files, both containing the pattern.
        std::fs::write(
            tmp.path().join("first.txt"),
            "match_me line1\nmatch_me line2\n",
        )
        .unwrap();
        // Small delay so mtime differs and order is deterministic.
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(tmp.path().join("second.txt"), "match_me line1\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "match_me".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("Found 3 matches"), "header: {text}");

        // Verify blank line separates the two file groups.
        // Output format: header\n{path1}:\n  Line ...\n  Line ...\n\n{path2}:\n  Line ...
        let lines: Vec<&str> = text.lines().collect();
        // Find the blank separator line between groups.
        let blank_positions: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.is_empty())
            .map(|(i, _)| i)
            .collect();
        assert!(
            !blank_positions.is_empty(),
            "expected blank line between file groups: {text}"
        );

        // Both files should appear.
        assert!(text.contains("first.txt:"), "first.txt missing: {text}");
        assert!(text.contains("second.txt:"), "second.txt missing: {text}");
        assert_eq!(output.match_count, 3);
    }

    // ── include_glob_filter ──────────────────────────────────────────

    #[tokio::test]
    async fn include_glob_filter() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("code.rs"), "fn hello() {}\n").unwrap();
        std::fs::write(tmp.path().join("code.py"), "def hello(): pass\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "hello".to_string(),
                path: None,
                include: Some("*.rs".to_string()),
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("code.rs"), "expected code.rs match: {text}");
        assert!(
            !text.contains("code.py"),
            "code.py should be excluded: {text}"
        );
        assert_eq!(output.match_count, 1);
    }

    // ── path_parameter_absolute ──────────────────────────────────────

    #[tokio::test]
    async fn path_parameter_absolute() {
        let tmp = TempDir::new().unwrap();
        let sub = tmp.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("target.txt"), "needle\n").unwrap();
        std::fs::write(tmp.path().join("root.txt"), "needle\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        // Pass an absolute path to the subdirectory.
        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "needle".to_string(),
                path: Some(sub.to_string_lossy().into_owned()),
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("target.txt"), "expected target.txt: {text}");
        assert!(
            !text.contains("root.txt"),
            "root.txt should be excluded: {text}"
        );
        assert_eq!(output.match_count, 1);
    }

    // ── path_parameter_relative ──────────────────────────────────────

    #[tokio::test]
    async fn path_parameter_relative() {
        let tmp = TempDir::new().unwrap();
        let sub = tmp.path().join("mydir");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("inner.txt"), "needle\n").unwrap();
        std::fs::write(tmp.path().join("outer.txt"), "needle\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        // Pass a relative path — should resolve against Cwd.
        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "needle".to_string(),
                path: Some("mydir".to_string()),
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("inner.txt"), "expected inner.txt: {text}");
        assert!(
            !text.contains("outer.txt"),
            "outer.txt should be excluded: {text}"
        );
        assert_eq!(output.match_count, 1);
    }

    // ── match_count_field ────────────────────────────────────────────

    #[tokio::test]
    async fn match_count_field() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("multi.txt"),
            "alpha\nbeta\nalpha again\nalpha third\n",
        )
        .unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "alpha".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        // Three lines contain "alpha".
        assert_eq!(output.match_count, 3);
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("Found 3 matches"), "header: {text}");
    }

    // ── file_matches_populated ───────────────────────────────────────

    #[tokio::test]
    async fn file_matches_populated() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("f.txt"),
            "line1 target\nline2\nline3 target\n",
        )
        .unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "target".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(output.file_matches.len(), 1);
        let fm = &output.file_matches[0];
        assert!(
            fm.path.contains("f.txt"),
            "path should contain f.txt: {}",
            fm.path
        );
        assert_eq!(fm.matches.len(), 2);

        // First match: line 1.
        assert_eq!(fm.matches[0].line_number, 1);
        assert!(fm.matches[0].content.contains("target"));
        // Second match: line 3.
        assert_eq!(fm.matches[1].line_number, 3);
        assert!(fm.matches[1].content.contains("target"));
    }

    // ── missing_cwd_resource ─────────────────────────────────────────

    #[tokio::test]
    async fn missing_cwd_resource() {
        let tool = GrepTool;
        let resources = Resources::new(); // No Cwd inserted.

        let result = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "anything".to_string(),
                path: None,
                include: None,
            },
        )
        .await;

        assert!(result.is_err(), "expected error for missing Cwd");
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("Cwd not available"),
            "wrong error message: {err:?}"
        );
    }

    // ── mtime_sorting ───────────────────────────────────────────────

    #[tokio::test]
    async fn mtime_sorting() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("old.txt"), "match\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(tmp.path().join("new.txt"), "match\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "match".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        let new_pos = text.find("new.txt").expect("new.txt not in output");
        let old_pos = text.find("old.txt").expect("old.txt not in output");
        assert!(
            new_pos < old_pos,
            "expected new.txt before old.txt (mtime sort): {text}"
        );
    }

    // ── match_cap_100 ───────────────────────────────────────────────

    #[tokio::test]
    async fn match_cap_100() {
        let tmp = TempDir::new().unwrap();
        let content: String = (0..150).map(|_| "pattern\n").collect();
        std::fs::write(tmp.path().join("big.txt"), &content).unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "pattern".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            output.match_count, 150,
            "match_count should be total: {text}"
        );
        assert!(
            text.contains("showing 100 of 150"),
            "expected truncation message: {text}"
        );
        // Count "  Line " prefixes — exactly 100 displayed lines.
        let displayed = text.matches("  Line ").count();
        assert_eq!(
            displayed, 100,
            "expected 100 displayed lines, got {displayed}: {text}"
        );
    }

    /// More stderr than a pipe holds, written before any stdout, must not stall the read of either.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_full_stderr_pipe_does_not_stall_the_read() {
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "head -c 300000 /dev/zero >&2; echo done"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (out, err, capped) = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            read_rg_output(&mut child, MAX_STDOUT_BYTES),
        )
        .await
        .expect("the read stalled on a full stderr pipe");
        assert_eq!(out, b"done\n");
        assert_eq!(err.len(), 300_000);
        assert!(!capped);
        let _ = child.wait().await;
    }

    /// Endless output stops at the byte cap, at a whole line, and the producer is killed.
    #[cfg(unix)]
    #[tokio::test]
    async fn stdout_is_cut_at_the_byte_cap_on_a_line_boundary() {
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "yes a-match-line"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (out, _err, capped) = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            read_rg_output(&mut child, 100_000),
        )
        .await
        .expect("the capped read did not return");
        assert!(capped);
        assert!(out.len() <= 100_000 && out.len() > 90_000, "{}", out.len());
        assert!(out.ends_with(b"a-match-line\n"));
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
            .await
            .expect("the producer was not killed")
            .unwrap();
        assert!(!status.success());
    }

    /// One line longer than the cap is still a match, not an empty result.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_single_line_past_the_byte_cap_is_kept_cut() {
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "head -c 300000 /dev/zero | tr '\\0' a"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (out, _err, capped) = read_rg_output(&mut child, 100_000).await;
        assert!(capped);
        assert_eq!(out.len(), 100_000);
        let _ = child.wait().await;
    }

    /// A long line is cut between characters, never inside one.
    #[tokio::test]
    async fn a_long_multibyte_line_is_cut_at_a_character() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("long.txt"),
            format!("pattern{}\n", "\u{e9}".repeat(1500)),
        )
        .unwrap();
        let output = fuigo_tool_runtime::Tool::run(
            &GrepTool,
            test_ctx(test_resources(tmp.path()).into_shared()),
            GrepInput {
                pattern: "pattern".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("\u{e9}..."), "{text}");
    }

    /// The user's own ripgrep configuration file does not change what the tool runs.
    #[tokio::test]
    async fn the_users_ripgrep_config_is_not_read() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("file.txt"), "pattern here\n").unwrap();
        let config = tmp.path().join("ripgreprc");
        std::fs::write(&config, "--no-such-flag\n").unwrap();
        let policy = crate::util::ShellEnvironmentPolicy {
            set: [(
                "RIPGREP_CONFIG_PATH".to_string(),
                config.to_string_lossy().into_owned(),
            )]
            .into(),
            ..Default::default()
        };
        let mut resources = test_resources(tmp.path());
        resources.insert(crate::types::resources::SearchEnvPolicy(policy));
        let output = fuigo_tool_runtime::Tool::run(
            &GrepTool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "pattern here".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(output.match_count, 1);
    }

    /// Keeping only the newest matches while reading shows what one sort of every match shows.
    #[tokio::test]
    async fn newest_matches_win_across_many_older_ones() {
        let tmp = TempDir::new().unwrap();
        let old: String = (0..450).map(|i| format!("pattern old {i}\n")).collect();
        std::fs::write(tmp.path().join("old.txt"), &old).unwrap();
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(tmp.path().join("old.txt"))
            .unwrap()
            .set_modified(past)
            .unwrap();
        std::fs::write(tmp.path().join("new.txt"), "pattern new 0\npattern new 1\n").unwrap();

        let output = fuigo_tool_runtime::Tool::run(
            &GrepTool,
            test_ctx(test_resources(tmp.path()).into_shared()),
            GrepInput {
                pattern: "pattern".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(output.match_count, 452, "{text}");
        assert!(text.contains("showing 100 of 452"), "{text}");
        let lines: Vec<&str> = text.lines().filter(|l| l.starts_with("  Line ")).collect();
        assert_eq!(lines.len(), 100);
        assert_eq!(lines[0], "  Line 1: pattern new 0");
        assert_eq!(lines[1], "  Line 2: pattern new 1");
        assert_eq!(lines[2], "  Line 1: pattern old 0");
        assert_eq!(lines[99], "  Line 98: pattern old 97");
    }

    // ── line_truncation_2000_chars ──────────────────────────────────

    #[tokio::test]
    async fn line_truncation_2000_chars() {
        let tmp = TempDir::new().unwrap();
        let long_line = format!("MATCH{}", "x".repeat(2500));
        std::fs::write(tmp.path().join("long.txt"), format!("{long_line}\n")).unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "MATCH".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        // Find the formatted "  Line N: ..." output line.
        let match_line = text
            .lines()
            .find(|l| l.trim_start().starts_with("Line "))
            .expect("no match line in output");
        assert!(
            match_line.ends_with("..."),
            "expected truncated line ending with '...': {match_line}"
        );
        // The displayed content after "  Line N: " should be at most 2003 chars (2000 + "...").
        let content_start = match_line.find(": ").unwrap() + 2;
        let display_content = &match_line[content_start..];
        assert!(
            display_content.len() <= 2003,
            "display content length {} exceeds 2003: {display_content}",
            display_content.len()
        );
    }

    // ── exit_code_1_no_matches ──────────────────────────────────────

    #[tokio::test]
    async fn exit_code_1_no_matches() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "hello world\n").unwrap();
        std::fs::write(tmp.path().join("b.txt"), "goodbye world\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "zzz_absolutely_nothing_zzz".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        assert_eq!(text.as_ref(), "No files found", "stdout: {text}");
        assert_eq!(output.match_count, 0);
    }

    // ── special_regex_chars ─────────────────────────────────────────

    #[tokio::test]
    async fn special_regex_chars() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("code.txt"), "log(err)\nlogout\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: r"log\(".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("log(err)"), "should match log(err): {text}");
        assert!(
            !text.contains("logout"),
            "should NOT match 'logout': {text}"
        );
        assert_eq!(output.match_count, 1);
    }

    // ── pipe_in_match_text ──────────────────────────────────────────

    #[tokio::test]
    async fn pipe_in_match_text() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("pipes.txt"), "a | b | c\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "a".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(output.file_matches.len(), 1);
        let line_match = &output.file_matches[0].matches[0];
        assert!(
            line_match.content.contains("a | b | c"),
            "pipe chars must survive parsing; got: {}",
            line_match.content
        );
    }

    // ── empty_pattern ───────────────────────────────────────────────

    #[tokio::test]
    async fn empty_pattern() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("any.txt"), "some content\n").unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let result = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "".to_string(),
                path: None,
                include: None,
            },
        )
        .await;

        // Empty pattern may match everything or produce an error from rg.
        // The key assertion: no panic, returns Ok.
        assert!(result.is_ok(), "empty pattern should not panic: {result:?}");
    }

    // ── exit_code_2_with_output ─────────────────────────────────────

    #[tokio::test]
    #[cfg(unix)]
    async fn exit_code_2_with_output() {
        // ripgrep returns exit code 2 when some paths are inaccessible
        // but valid matches exist in other files.
        // We trigger this by creating a broken symlink alongside a real file.
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("real.txt"), "findme\n").unwrap();
        // Create a broken symlink: link -> nonexistent_target
        std::os::unix::fs::symlink(
            tmp.path().join("nonexistent_target"),
            tmp.path().join("broken_link"),
        )
        .unwrap();

        let tool = GrepTool;
        let resources = test_resources(tmp.path());

        let output = fuigo_tool_runtime::Tool::run(
            &tool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "findme".to_string(),
                path: None,
                include: None,
            },
        )
        .await
        .unwrap();

        let text = String::from_utf8_lossy(&output.stdout);
        // We expect the match from real.txt to be present.
        assert!(
            text.contains("real.txt"),
            "expected real.txt match in output: {text}"
        );
        // Note: ripgrep's --no-messages flag suppresses error messages so rg
        // may not return exit code 2 for a broken symlink. If rg returns 0
        // instead, the "(Some paths were inaccessible)" message won't appear.
        // We still verify the match was found; the exit-code-2 path is
        // exercised only when rg actually reports partial errors.
        assert!(output.match_count >= 1, "should have at least 1 match");
    }

    // ── exit_code_2_without_output ──────────────────────────────────

    // Skipped: triggering ripgrep exit code 2 with zero stdout (errors
    // only, no matches) is impractical in a unit test with real `rg`.
    // The code path (line 189) returns "No files found" and is simple
    // enough to verify by inspection. Documented as a known gap.

    /// P166 Grok r5 MEDIUM 3 sweep: ripgrep searches an explicitly named path even when it is gitignored, so with
    /// `RespectGitignore` on, an ignored search path (logical or physical) is refused like `read_file` refuses it.
    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_grep_refuses_ignored_logical_path_behind_symlink() {
        let repo = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("key.txt"), "TOP SECRET\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.path().join("secret")).unwrap();
        let canonical = dunce::canonicalize(repo.path()).unwrap();
        let mut builder = ignore::gitignore::GitignoreBuilder::new(&canonical);
        builder.add_line(None, "secret/").unwrap();
        let mut resources = test_resources(repo.path());
        resources.insert(crate::types::resources::GitignoreFilter::new(
            builder.build().unwrap(),
            canonical,
        ));
        resources.insert(crate::types::resources::RespectGitignore(true));
        let output = fuigo_tool_runtime::Tool::run(
            &GrepTool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "SECRET".to_string(),
                path: Some("secret/key.txt".to_string()),
                include: None,
            },
        )
        .await
        .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(!text.contains("TOP SECRET"), "{text}");
        assert!(text.contains("ignored by .gitignore"), "{text}");
        assert_eq!(output.match_count, 0);
    }

    /// What the OpenCode `grep` tool prints for `FAKE`.
    #[cfg_attr(not(unix), allow(dead_code))]
    async fn oc_grep_text(
        cwd: std::path::PathBuf,
        path: Option<String>,
        deny: Option<Vec<String>>,
    ) -> String {
        let mut resources = test_resources(&cwd);
        if let Some(deny) = deny {
            resources.insert(crate::types::resources::DenyReadGlobs(deny));
        }
        let out = fuigo_tool_runtime::Tool::run(
            &GrepTool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "FAKE".to_string(),
                path,
                include: None,
            },
        )
        .await
        .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// P198 r2: absolute rule (also outside the cwd and through a symlinked cwd), bare name and siblings.
    #[cfg(unix)]
    #[tokio::test]
    async fn read_rules_follow_the_policy_matcher() {
        crate::util::read_deny::fixture::check_grep(|cwd, path, deny| async move {
            oc_grep_text(cwd, path, Some(deny)).await
        })
        .await;
    }

    /// W-SEC-20: a search rooted at `/proc`, at a symlink to it, or over a workspace linking into it returns no process
    /// private file, with no rules.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_proc_root_returns_no_process_private_file() {
        crate::util::read_deny::fixture::check_process_roots(|cwd, root, pattern| async move {
            let out = fuigo_tool_runtime::Tool::run(
                &GrepTool,
                test_ctx(test_resources(&cwd).into_shared()),
                GrepInput {
                    pattern,
                    path: Some(root),
                    include: Some("comm".to_string()),
                },
            )
            .await
            .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        })
        .await;
    }

    /// P198 round 4: binary notices, odd names, a failing ripgrep and "nothing denied" through the `--json` records.
    #[cfg(unix)]
    #[tokio::test]
    async fn json_records_hide_denied_files() {
        crate::util::read_deny::fixture::check_round4(|cwd, path, deny| async move {
            oc_grep_text(cwd, path, Some(deny)).await
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rules_that_are_not_total_do_not_hide_a_directory() {
        crate::util::read_deny::fixture::check_round4_rules(|cwd, path, deny| async move {
            oc_grep_text(cwd, path, Some(deny)).await
        })
        .await;
    }

    /// P198 r2: a denied explicit file, also through a symlink, is refused (the tool has one output mode).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_denied_explicit_file_is_refused() {
        crate::util::read_deny::fixture::check_explicit_file(|cwd, path, deny| async move {
            oc_grep_text(cwd, Some(path), Some(deny)).await
        })
        .await;
    }

    /// P198 r2: an empty rule list prints the same bytes as no rule object.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_empty_rule_list_changes_nothing() {
        let t = crate::util::read_deny::fixture::tree();
        let none = oc_grep_text(t.proj.clone(), None, None).await;
        assert!(none.contains("key_material.txt"), "{none}");
        let empty = oc_grep_text(t.proj.clone(), None, Some(Vec::new())).await;
        // Same bytes up to ripgrep's parallel line order.
        assert_eq!(
            crate::util::read_deny::fixture::sorted_lines(&none),
            crate::util::read_deny::fixture::sorted_lines(&empty)
        );
    }

    /// P198 round 3: results are post-filtered by the policy matcher.
    #[cfg(unix)]
    #[tokio::test]
    async fn results_are_post_filtered_by_the_policy_matcher() {
        crate::util::read_deny::fixture::check_round3(|cwd, path, deny| async move {
            oc_grep_text(cwd, path, Some(deny)).await
        })
        .await;
    }

    /// P198 round 3: when every match is denied the tool says so, and a denied file is not in the match count.
    #[cfg(unix)]
    #[tokio::test]
    async fn denied_matches_are_not_counted() {
        let t = crate::util::read_deny::fixture::tree();
        let mut resources = test_resources(&t.proj);
        resources.insert(crate::types::resources::DenyReadGlobs(vec![
            "**/*.txt".to_string(),
        ]));
        let out = fuigo_tool_runtime::Tool::run(
            &GrepTool,
            test_ctx(resources.into_shared()),
            GrepInput {
                pattern: "FAKE".to_string(),
                path: Some("secrets".to_string()),
                include: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            out.match_count,
            0,
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("No files found"));
    }
}
