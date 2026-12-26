use std::io::Write as _;

use anyhow::Result;
use clap::Subcommand;
use fuigo_shell::agent::config::Config as AgentConfig;
use fuigo_shell::auth::{AuthManager, try_ensure_fresh_auth};
use fuigo_shell::session::merge::MergedSession;
use fuigo_shell::session::persistence::{
    DeleteSessionError, MAX_TITLE_SCALARS, delete_session_history_with_confirmation,
    sanitize_rename_title,
};
use fuigo_shell::util::fuigo_home::fuigo_home;
#[derive(Debug, clap::Args, Clone)]
pub struct SessionsArgs {
    #[command(subcommand)]
    command: SessionsCommand,
}

#[derive(Debug, Subcommand, Clone)]
enum SessionsCommand {
    /// List recent sessions (same as search with no query)
    List {
        /// Maximum number of sessions to show
        #[arg(short = 'n', long, default_value = "20")]
        limit: usize,
    },
    /// Search sessions by keyword
    Search {
        /// Search query (searches summaries and first prompts).
        query: String,
        /// Maximum number of sessions to show
        #[arg(short = 'n', long, default_value = "20")]
        limit: usize,
    },
    /// Permanently delete a session from history
    Delete {
        /// Session id to delete.
        id: String,
    },
}

pub async fn run(args: SessionsArgs, agent_config: &AgentConfig) -> Result<()> {
    // Best-effort only: never force an interactive public login here
    // Enterprise deployments may configure only a deployment_key and a custom fuigo_api_base_url
    // If the user has previously run the interactive `fuigo` TUI (which succeeds for these setups), any cached credential is used
    // Otherwise we still proceed so the SessionRegistryClient can use the deployment_key when talking to the custom proxy
    let auth = try_ensure_fresh_auth(&agent_config.fuigo_com_config).await;

    let auth_manager = std::sync::Arc::new(AuthManager::new(
        &fuigo_home(),
        agent_config.fuigo_com_config.clone(),
    ));

    let client = fuigo_shell::agent::session_registry_client::SessionRegistryClient::new(
        agent_config.endpoints.proxy_url(),
        String::new(),
    )
    .with_deployment_key(agent_config.endpoints.deployment_key.clone())
    .with_alpha_test_key(agent_config.endpoints.alpha_test_key.clone())
    .with_auth(auth_manager.clone());

    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());

    match args.command {
        SessionsCommand::List { limit } => {
            let sessions = fuigo_shell::session::merge::fetch_merged(
                Some(&client),
                Some(fuigo_paths::path_key(&cwd).as_str()),
                fuigo_shell::session::merge::CwdScope::WithSiblings,
                None,
                limit,
                // The CLI listing is an inventory, not the resume picker.
                fuigo_shell::session::visibility::HeadlessPolicy::Include,
            )
            .await;
            print_sessions_grouped(&sessions);
        }
        SessionsCommand::Search { query, limit } => {
            use fuigo_shell::session::merge::REMOTE_TIMEOUT;
            use fuigo_shell::session::storage::search::{
                IndexDecision, SessionSearchRequest, execute_search,
            };
            use std::collections::HashSet;

            // Search is the only subcommand that reads the index, so it is the only one to start one
            let search = fuigo_shell::session::storage::search::start_if_enabled(agent_config);

            let req = SessionSearchRequest {
                query,
                cwd: Some(fuigo_paths::path_key(&cwd)),
                limit,
                offset: 0,
                include_content: true,
            };
            let root = fuigo_home();

            let remote_limit = (limit * 3).max(100) as i64;
            let (local_resp, remote_results) = tokio::join!(
                execute_search(IndexDecision::settled(&search), &root, &req),
                async {
                    tokio::time::timeout(
                        REMOTE_TIMEOUT,
                        client.search(Some(&req.query), remote_limit),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        fuigo_tty_utils::cli_eprintln!("warning: remote session search timed out");
                        Ok(Vec::new())
                    })
                    .unwrap_or_else(|e| {
                        fuigo_tty_utils::cli_eprintln!(
                            "warning: remote session search failed: {}",
                            fuigo_tty_utils::untrusted(e)
                        );
                        Vec::new()
                    })
                }
            );

            let resp = local_resp?;
            if let Some(by) = search.off_reason() {
                fuigo_tty_utils::cli_eprintln!(
                    "warning: local session search is off ({}); searched remote sessions only.",
                    fuigo_tty_utils::untrusted(by)
                );
            }
            let local_ids: HashSet<&str> =
                resp.results.iter().map(|r| r.session_id.as_str()).collect();

            for hit in &resp.results {
                let title = title_cell(&hit.title, MAX_TITLE_SCALARS);
                let time = chrono::DateTime::from_timestamp(hit.updated_at_unix, 0)
                    .map(|dt| {
                        dt.with_timezone(&chrono::Local)
                            .format("%b %d, %l:%M%P")
                            .to_string()
                    })
                    .unwrap_or_default();
                fuigo_tty_utils::cli_println!(
                    "{} (score: {:.2})  {}\n  {}\n  {}",
                    fuigo_tty_utils::untrusted(&hit.session_id),
                    hit.score,
                    fuigo_tty_utils::untrusted(time),
                    fuigo_tty_utils::untrusted(title),
                    fuigo_tty_utils::untrusted(listing_text(
                        hit.snippet.as_deref().unwrap_or(""),
                        usize::MAX
                    ))
                );
            }

            let remaining = limit.saturating_sub(resp.results.len());
            let mut remote_shown = 0usize;
            for r in &remote_results {
                if remote_shown >= remaining {
                    break;
                }
                if local_ids.contains(r.session_id.as_str()) {
                    continue;
                }
                let title = title_cell(&r.summary, MAX_TITLE_SCALARS);
                let time = chrono::DateTime::parse_from_rfc3339(&r.updated_at)
                    .map(|dt| {
                        dt.with_timezone(&chrono::Local)
                            .format("%b %d, %l:%M%P")
                            .to_string()
                    })
                    .unwrap_or_default();
                let snippet = listing_text(r.first_prompt.as_deref().unwrap_or(""), SNIPPET_CHARS);
                fuigo_tty_utils::cli_println!(
                    "{} (remote)  {}\n  {}\n  {}",
                    fuigo_tty_utils::untrusted(&r.session_id),
                    fuigo_tty_utils::untrusted(time),
                    fuigo_tty_utils::untrusted(title),
                    fuigo_tty_utils::untrusted(snippet)
                );
                remote_shown += 1;
            }

            fuigo_tty_utils::cli_println!("\nTotal: {}", resp.results.len() + remote_shown);
        }
        SessionsCommand::Delete { id } => {
            // Always attempt the remote delete when authenticated and not ZDR; `list` and `search` likewise query remote unconditionally
            // Gating on storage mode is impossible here: the CLI builds config without remote settings
            // The backend delete is idempotent (a `404` is treated as success), so local-only sessions with no remote copy are safe
            // ZDR teams never upload, so there is nothing remote to delete.
            let needs_remote = auth.as_ref().is_some_and(|a| !a.is_zdr_team());

            // Pass `cwd = None` so the session is found by id regardless of which workspace it was created in
            // The local delete still uses the resolved per-session cwd
            // No search handle: the eviction inside prunes the row from another process's index, so a delete never needs one of its own
            let delete = |confirmed| {
                delete_session_history_with_confirmation(
                    &id,
                    None,
                    needs_remote,
                    auth_manager.clone(),
                    None,
                    confirmed,
                )
            };
            let deletion = match delete(false).await {
                Err(DeleteSessionError::OwnerUnknown) => {
                    fuigo_tty_utils::cli_print!("{} [y/N] ", DeleteSessionError::OwnerUnknown);
                    std::io::stdout().flush()?;
                    let mut answer = String::new();
                    if std::io::stdin().read_line(&mut answer)? == 0 {
                        anyhow::bail!("Stdin closed before confirmation. Nothing was deleted.");
                    }
                    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                        fuigo_tty_utils::cli_println!("Cancelled.");
                        return Ok(());
                    }
                    delete(true).await?
                }
                result => result?,
            };

            if deletion.any_removed() {
                fuigo_tty_utils::cli_println!(
                    "Deleted session {}",
                    fuigo_tty_utils::untrusted(&id)
                );
            } else {
                fuigo_tty_utils::cli_println!(
                    "No session found with id {}.",
                    fuigo_tty_utils::untrusted(&id)
                );
            }
        }
    }

    Ok(())
}

const LIST_SUMMARY_CHARS: usize = 50;
/// Remote first-prompt snippets only; a local hit is already an FTS window around the match, kept whole.
const SNIPPET_CHARS: usize = 80;

/// The one cleaner for every title and snippet `sessions list` and `sessions search` print: whitespace runs (newlines
/// included) become one space, then the session-title sanitizer drops escape sequences and controls, then the cap.
fn listing_text(raw: &str, max_chars: usize) -> String {
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    sanitize_rename_title(&flat)
        .chars()
        .take(max_chars)
        .collect()
}

/// A search hit's title cell; blank after cleaning reads `(untitled)`.
fn title_cell(raw: &str, max_chars: usize) -> String {
    let title = listing_text(raw, max_chars);
    if title.is_empty() {
        "(untitled)".to_owned()
    } else {
        title
    }
}

/// Print sessions grouped by worktree label, preserving the original table format with a `Label: <label>` header before each group.
fn print_sessions_grouped(sessions: &[MergedSession]) {
    if sessions.is_empty() {
        fuigo_tty_utils::cli_println!("No sessions found.");
        return;
    }

    // Group by worktree_label, sort alphabetically, None last.
    let mut groups: std::collections::BTreeMap<Option<&str>, Vec<&MergedSession>> =
        std::collections::BTreeMap::new();
    for s in sessions {
        groups
            .entry(s.worktree_label.as_deref())
            .or_default()
            .push(s);
    }

    let header = format!(
        "{:<36}  {:<10}  {:<10}  {:<10}  {}",
        "SESSION ID", "CREATED", "UPDATED", "STATUS", "SUMMARY"
    );

    // Labeled groups first (alphabetical), then unlabeled last.
    let none_group = groups.remove(&None);
    let print_group = |label_line: &str, members: &[&MergedSession]| {
        fuigo_tty_utils::cli_println!("\n{}", fuigo_tty_utils::untrusted(label_line));
        fuigo_tty_utils::cli_println!("{header}");
        for s in members {
            let first_line = s
                .first_prompt
                .as_deref()
                .and_then(|fp| fp.lines().find(|l| !l.trim().is_empty()))
                .unwrap_or("");
            let mut truncated = listing_text(&s.summary, LIST_SUMMARY_CHARS);
            if truncated.is_empty() {
                truncated = listing_text(first_line, LIST_SUMMARY_CHARS);
            }
            if truncated.is_empty() {
                truncated = "(no summary)".to_owned();
            }
            let created = &s.created_at[..s.created_at.len().min(10)];
            let updated = &s.updated_at[..s.updated_at.len().min(10)];
            fuigo_tty_utils::cli_println!(
                "{}  {}  {}  {}  {}",
                fuigo_tty_utils::untrusted(&s.session_id),
                fuigo_tty_utils::untrusted(created),
                fuigo_tty_utils::untrusted(updated),
                fuigo_tty_utils::untrusted(&s.source),
                fuigo_tty_utils::untrusted(truncated)
            );
        }
    };

    for (label, members) in &groups {
        let line = format!("Label: {}", label.unwrap_or(""));
        print_group(&line, members);
    }
    if let Some(members) = &none_group {
        print_group("(no label)", members);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W-CLI-21: list and search clean titles and snippets through one function, escape sequences included.
    #[test]
    fn sessions_list_and_search_use_one_title_sanitizer() {
        let dirty = "  \x1b[31mFix\x1b[0m the\nlogin\u{202e} bug ";
        assert_eq!(listing_text(dirty, LIST_SUMMARY_CHARS), "Fix the login bug");
        assert_eq!(title_cell(dirty, MAX_TITLE_SCALARS), "Fix the login bug");
        assert_eq!(title_cell("\x1b[0m \n", MAX_TITLE_SCALARS), "(untitled)");
        assert_eq!(listing_text("abcdef", 3), "abc");
        assert_eq!(
            listing_text(
                "\x1b]8;;https://x.invalid\x1b\\link\x1b]8;;\x1b\\",
                SNIPPET_CHARS
            ),
            "link"
        );
    }
}
