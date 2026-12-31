use crate::session::user_message::user_query;
use agent_client_protocol::{self as acp, ImageContent};
use fuigo_workspace::file_system::{
    FileReference, open_before_check, oversize_stub, read_same_file_lines,
    render_embedded_resource, render_file_bytes, same_file_len,
};
use fuigo_workspace::permission::{AccessKind, Decision, PermissionHandle};
use serde::Deserialize;
use std::path::{Path, PathBuf};
/// Some templates put `<user_query>` last (context first); Fuigo puts it first.
/// Keeping them separate lets the caller truncate context without searching for the query boundary in a flat string.
#[derive(Debug, Clone)]
pub struct ParsedPrompt {
    /// Context blocks: `<attached_files>` payloads and resource-link sections.
    /// Fuigo mode may include editor open/focus metadata; the compat mode does not.
    /// Empty string when there is no context.
    pub context: String,
    /// The user's query, already wrapped in `<user_query>` tags (or raw when verbatim).
    pub query: String,
    /// Skill information block: `<skill_information>` envelope with expanded skill content.
    /// Empty string when no skills were invoked.
    pub skill_information: String,
    pub images: Vec<ImageContent>,
    /// Whether the prompt was parsed in query-last mode.
    pub is_cursor: bool,
    /// One line per `@file` mention a Read rule kept out of the context, for the user to see.
    pub read_notices: Vec<String>,
}
impl ParsedPrompt {
    pub fn assemble(&self) -> String {
        Self::assemble_parts_with_skills(
            &self.context,
            &self.query,
            &self.skill_information,
            self.is_cursor,
        )
    }
    /// Layout:
    /// - **Fuigo mode:** `<user_query>`, then `<skill_information>`, then context
    /// - **Query-last mode:** context, then `<user_query>`, then `<skill_information>`
    ///
    /// The `<skill_information>` block always follows `<user_query>` immediately.
    /// This way the model sees the user's request and skill instructions together.
    pub fn assemble_parts_with_skills(
        context: &str,
        query: &str,
        skill_information: &str,
        is_cursor: bool,
    ) -> String {
        let query_block = if skill_information.is_empty() {
            query.to_string()
        } else {
            format!("{query}\n{skill_information}")
        };
        if context.is_empty() {
            return query_block;
        }
        let _ = is_cursor;
        format!("{query_block}\n\n{context}")
    }
}
/// When `is_cursor` is true, produces query-last format output:
/// - `<attached_files>` (bare), resource links, then `<user_query>` last
/// - File references use `<code_selection>` tags
///
/// When `is_cursor` is false, produces original Fuigo-format output:
/// - `<user_query>` first, then `<system-reminder>` wrapped `<attached_files>` and resource links
/// - File references use `<file_contents>` tags
pub async fn parse_prompt(
    prompt: &[acp::ContentBlock],
    working_directory: PathBuf,
    _session_info: &crate::session::info::Info,
    verbatim: bool,
    is_cursor: bool,
) -> Result<ParsedPrompt, acp::Error> {
    parse_prompt_with_skills(
        prompt,
        working_directory,
        _session_info,
        super::InputAuthority::HumanIntent,
        verbatim,
        is_cursor,
        String::new(),
        None,
    )
    .await
}
/// S1.3: an ALLOW-list. Only these authorities may expand `@file` mentions and resource links; any authority not named
/// here (model-authored, peer, or one added later) gets no expansion until someone deliberately adds it.
pub(crate) fn file_expansion_allowed(authority: super::InputAuthority) -> bool {
    matches!(authority, super::InputAuthority::HumanIntent)
}
/// This is the full-featured entry point. `parse_prompt` delegates here with an empty `skill_information` string for backward compatibility.
pub(crate) async fn parse_prompt_with_skills(
    prompt: &[acp::ContentBlock],
    working_directory: PathBuf,
    _session_info: &crate::session::info::Info,
    authority: super::InputAuthority,
    verbatim: bool,
    is_cursor: bool,
    skill_information: String,
    // The session's permission manager: `@file` mentions take the read_file tool's Read deny/ask rules.
    read_gate: Option<ReadGate<'_>>,
) -> Result<ParsedPrompt, acp::Error> {
    let allows_file_expansion =
        file_expansion_allowed(authority) && !crate::extensions::prompt_meta::dictated(prompt);
    let mut message_parts: Vec<String> = Vec::new();
    let mut image_parts = Vec::new();
    let mut resource_links = Vec::new();
    let mut embedded_resources = Vec::new();
    for block in prompt {
        match block {
            acp::ContentBlock::Text(text) => message_parts.push(text.text.clone()),
            // A peer message is text only: an image or embedded resource block is dropped, never rendered into the turn.
            acp::ContentBlock::Image(_) | acp::ContentBlock::Resource(_)
                if authority == super::InputAuthority::PeerUntrusted => {}
            acp::ContentBlock::Image(image_content) => image_parts.push(image_content.clone()),
            acp::ContentBlock::ResourceLink(link) => {
                resource_links.push(link.clone());
                if allows_file_expansion && link.meta.is_none() {
                    let path = extract_path_from_uri(link);
                    message_parts.push(format!("@{path}"));
                }
            }
            acp::ContentBlock::Resource(resource) => embedded_resources.push(resource.clone()),
            other => {
                return Err(crate::acp_error::invalid_params(format!(
                    "unsupported content block in prompt: {other:?}"
                )));
            }
        }
    }
    let message = message_parts.join(" ");
    let file_ref_tokens = if allows_file_expansion {
        collect_file_references(&message)
    } else {
        Vec::new()
    };
    let mut file_ref_contents = Vec::new();
    let mut read_notices = Vec::new();
    for token in file_ref_tokens {
        let Some(mut file_ref) = FileReference::parse(&token) else {
            continue;
        };
        // Unix: `HOME`, or the user database's home looked up off this task and bounded. Windows:
        // the profile home 1.0.50 used (`USERPROFILE`, round-5 L5).
        #[cfg(unix)]
        let home = fuigo_workspace::permission::tilde_home_bounded().await;
        #[cfg(not(unix))]
        let home = fuigo_dirs::home_dir();
        file_ref.path = resolve_reference_path(
            &file_ref.path.to_string_lossy(),
            &working_directory,
            home.as_deref(),
        );
        // The check runs whether or not the path exists, and a restricted mention is never attached, so a file
        // created between the check and the read below cannot slip in. Only an entry that exists (a dangling symlink
        // included) gets a notice: prose like `@eN` or `@scope/pkg` names nothing. The file the mention resolves to
        // now is checked as well and is the one read, through a handle opened before the check that must still be the
        // file the target names after it, so a link retargeted (or a file replaced) meanwhile inlines nothing.
        // File I/O on the blocking pool, as the read below (round-4 L3).
        let path = file_ref.path.clone();
        let (target, opened) = tokio::task::spawn_blocking(move || {
            let target = dunce::canonicalize(&path).ok();
            let opened = target.as_deref().and_then(open_before_check);
            (target, opened)
        })
        .await
        .unwrap_or((None, None));
        let mut notice =
            read_restricted_notice(read_gate, &file_ref.path, &working_directory).await;
        if notice.is_none()
            && let Some(target) = target.as_deref().filter(|target| *target != file_ref.path)
        {
            notice = read_restricted_notice(read_gate, target, &working_directory).await;
        }
        if let Some(notice) = notice {
            if std::fs::symlink_metadata(&file_ref.path).is_ok() {
                read_notices.push(notice);
            }
            continue;
        }
        let read = match (target, opened) {
            (Some(target), Some(opened)) => {
                let mention = file_ref.clone();
                let lines = file_ref.start_line.zip(file_ref.end_line);
                // A whole-file mention of a huge file is stubbed from its size (once it is the checked file), unread.
                tokio::task::spawn_blocking(move || {
                    match same_file_len(&target, &opened)
                        .and_then(|len| oversize_stub(&mention, len))
                    {
                        Some(stub) => Err(stub),
                        None => Ok(read_same_file_lines(&target, opened, lines)),
                    }
                })
                .await
                .unwrap_or(Ok(None))
            }
            _ => Ok(None),
        };
        let rendered_file = match read {
            Ok(bytes) => render_file_bytes(&file_ref, bytes, is_cursor),
            Err(stub) => Some(stub),
        };
        let success = rendered_file.is_some();
        tracing::info_span!("at_mention", mention_type = "file", success).in_scope(|| {});
        if let Some(rendered_file) = rendered_file {
            file_ref_contents.push(rendered_file);
        }
    }
    let mut embedded_contents = Vec::new();
    for resource in &embedded_resources {
        if let Some(rendered) = render_embedded_resource(resource, is_cursor).await {
            embedded_contents.push(rendered);
        }
    }
    let parsed = render_message(
        message,
        embedded_contents,
        file_ref_contents,
        &resource_links,
        verbatim,
        is_cursor,
    );
    Ok(ParsedPrompt {
        context: parsed.0,
        query: parsed.1,
        skill_information,
        images: image_parts,
        is_cursor,
        read_notices,
    })
}

/// The permission manager an `@file` mention or a pasted image is checked against, and whether a PreToolUse hook may
/// run on the real read: such a hook could ask, so an ask is then never waived (always-approve, prompt policy allow).
#[derive(Clone, Copy)]
pub(crate) struct ReadGate<'a> {
    pub(crate) handle: &'a PermissionHandle,
    pub(crate) hook_may_ask: bool,
}

impl<'a> From<&'a PermissionHandle> for ReadGate<'a> {
    /// No hook can ask.
    fn from(handle: &'a PermissionHandle) -> Self {
        Self {
            handle,
            hook_may_ask: false,
        }
    }
}

/// The notice to show instead of attaching `path` when a Read rule denies it or asks for it: the same decide-only
/// evaluation the read_file tool's policy check runs, with no prompt. An ask is not inlined (no prompt exists here).
async fn read_restricted_notice(
    gate: Option<ReadGate<'_>>,
    path: &Path,
    cwd: &Path,
) -> Option<String> {
    let access = AccessKind::Read(Some(path.to_string_lossy().into_owned()));
    let gate = gate?;
    let why = match gate
        .handle
        .configured_restriction(access, cwd.to_path_buf(), gate.hook_may_ask)
        .await?
    {
        // The policy also asks when a symlink on the path cannot be followed, with no rule matched.
        Decision::Ask if unresolvable_symlink(&cwd.join(path)) => {
            "its symlink target could not be resolved, so reading it requires approval".to_owned()
        }
        Decision::Ask => "a Read rule requires approval to read it".to_owned(),
        Decision::Reject(reason) => format!("the permission check could not run ({reason})"),
        _ => "a Read rule denies it".to_owned(),
    };
    Some(format!("{} was not attached: {why}.", path.display()))
}

/// Whether `path` is a symlink, or runs through one, that does not resolve.
fn unresolvable_symlink(path: &Path) -> bool {
    dunce::canonicalize(path).is_err()
        && path
            .ancestors()
            .any(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()))
}

/// File-backed attachments follow the same Read rules as file mentions.
pub(crate) async fn drop_read_restricted_images(
    images: &mut Vec<ImageContent>,
    gate: ReadGate<'_>,
    cwd: &Path,
) -> (Vec<String>, Vec<usize>) {
    let mut notices = Vec::new();
    let mut kept = Vec::with_capacity(images.len());
    let mut indices = Vec::with_capacity(images.len());
    for (index, image) in images.drain(..).enumerate() {
        // The path the image was named by, its canonical target now, and the target recorded in its `file://` uri when it
        // was loaded (a link retargeted since must not hide what was read): a rule on any one keeps it out.
        let written = fuigo_shared::placeholder_images::image_read_path(&image);
        let canonical = written
            .as_deref()
            .and_then(|path| dunce::canonicalize(path).ok());
        let loaded = image
            .uri
            .as_deref()
            .and_then(fuigo_shared::placeholder_images::canonical_from_file_uri);
        let mut paths: Vec<PathBuf> = written.into_iter().chain(canonical).chain(loaded).collect();
        paths.dedup();
        let mut notice = None;
        for path in &paths {
            notice = read_restricted_notice(Some(gate), path, cwd).await;
            if notice.is_some() {
                break;
            }
        }
        match notice {
            Some(notice) => notices.push(notice),
            None => {
                kept.push(image);
                indices.push(index);
            }
        }
    }
    *images = kept;
    (notices, indices)
}
/// Returns `(context, query)`, the two halves of the prompt kept separate.
/// The caller can truncate context without searching for the query boundary.
fn render_message(
    message: String,
    embedded_contents: Vec<String>,
    file_ref_contents: Vec<String>,
    resource_links: &[acp::ResourceLink],
    verbatim: bool,
    is_cursor: bool,
) -> (String, String) {
    let all_attached_contents: Vec<String> = embedded_contents
        .into_iter()
        .chain(file_ref_contents)
        .collect();
    let wrap = |msg: String| -> String { if verbatim { msg } else { user_query(msg) } };
    let query = wrap(message);
    let _ = is_cursor;
    let mut context = String::new();
    if !all_attached_contents.is_empty() {
        context.push_str(&format!(
            r#"<system-reminder>
Below are some potentially helpful/relevant pieces of information for figuring out how to respond

<attached_files>

{}

</attached_files>

</system-reminder>"#,
            all_attached_contents.join("\n\n"),
        ));
    }
    if !resource_links.is_empty() {
        if !context.is_empty() {
            context.push_str("\n\n");
        }
        context.push_str(&render_resource_links_fuigo(resource_links));
    }
    (context, query)
}
/// Where a typed `@path` points.
/// `~/` and a lone `~` mean the home folder, an absolute path stays itself, anything else is relative to the working directory.
/// A leading `!` is the hidden-files marker the picker understands (`@!.env`) and is dropped, unless a file really is named with that `!`.
///
/// This only maps the typed text to a path.
/// Reading it still happens only for a human-typed prompt (`file_expansion_allowed`), exactly as for an absolute `@/path` today.
fn resolve_reference_path(raw: &str, working_directory: &Path, home: Option<&Path>) -> PathBuf {
    resolve_reference_path_for(raw, working_directory, home, cfg!(windows))
}

fn resolve_reference_path_for(
    raw: &str,
    working_directory: &Path,
    home: Option<&Path>,
    windows: bool,
) -> PathBuf {
    let raw = match raw.strip_prefix('!') {
        Some(rest) if !rest.is_empty() && !working_directory.join(raw).exists() => rest,
        _ => raw,
    };
    let expanded = match (raw, home) {
        ("~", Some(home)) => home.to_path_buf(),
        (_, Some(home)) if raw.starts_with("~/") || (windows && raw.starts_with("~\\")) => {
            home.join(&raw[2..])
        }
        _ => PathBuf::from(raw),
    };
    working_directory.join(expanded)
}

fn collect_file_references(message: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut i = 0;
    while i < message.len() {
        if !message.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let Some(at_symbol_offset) = message[i..].find('@') else {
            break;
        };
        let at = i + at_symbol_offset;
        if !message.is_char_boundary(at) {
            i = at.saturating_add(1);
            continue;
        }
        let start = at + '@'.len_utf8();
        if start > message.len() || !message.is_char_boundary(start) {
            break;
        }
        if let Some(ch) = message[..at].chars().next_back()
            && (ch.is_alphanumeric() || ch == '_')
        {
            i = start;
            continue;
        }
        let rest = &message[start..];
        let token = rest.split_whitespace().next().unwrap_or("");
        // The same reference twice attaches the file once
        if !token.is_empty() && !paths.iter().any(|p| p == token) {
            paths.push(token.to_string());
        }
        i = start + token.len().max(1);
        while i < message.len() && !message.is_char_boundary(i) {
            i += 1;
        }
    }
    paths
}
#[derive(Debug, Deserialize)]
struct CursorPosition {
    line: u64,
    column: u64,
}
#[derive(Debug, Deserialize)]
#[serde(tag = "fileState")]
enum FileState {
    /// The file is currently visible in the editor
    #[serde(rename = "focused")]
    Focused { cursor: CursorPosition },
    /// The file is open in a tab but not currently visible
    #[serde(rename = "open")]
    Open,
}
#[derive(Debug, Deserialize)]
struct EditorMeta {
    source: String,
    #[serde(flatten)]
    file_state: FileState,
}
fn parse_editor_meta(link: &acp::ResourceLink) -> Option<EditorMeta> {
    let meta_value = link.meta.as_ref()?;
    let editor_meta: EditorMeta =
        serde_json::from_value(serde_json::Value::Object(meta_value.clone())).ok()?;
    if editor_meta.source != "editor" {
        return None;
    }
    Some(editor_meta)
}
fn extract_path_from_uri(link: &acp::ResourceLink) -> String {
    if let Some(path) = link.uri.strip_prefix("file://") {
        path.to_string()
    } else {
        link.name.clone()
    }
}
fn render_regular_links(links: &[&acp::ResourceLink]) -> String {
    let mut s =
        String::from("Below is data for the files mentioned by the user\nReferenced resources:\n");
    for (idx, link) in links.iter().enumerate() {
        let label = link
            .title
            .as_deref()
            .or(link.description.as_deref())
            .unwrap_or(&link.name);
        if let Some(size) = link.size {
            s.push_str(&format!("{idx}. {label} -> {} (~{size} bytes)\n", link.uri));
        } else {
            s.push_str(&format!("{idx}. {label} -> {}\n", link.uri));
        }
    }
    s.trim_end_matches('\n').to_string()
}
/// Fuigo-format resource links: `<focused_files>` / `<open_files>` with metadata inside a `<system-reminder>` wrapper.
fn render_resource_links_fuigo(resource_links: &[acp::ResourceLink]) -> String {
    let mut regular_links = Vec::new();
    let mut focused_files = Vec::new();
    let mut open_files = Vec::new();
    for link in resource_links {
        match parse_editor_meta(link) {
            Some(EditorMeta {
                file_state: FileState::Focused { cursor },
                ..
            }) => {
                focused_files.push((extract_path_from_uri(link), cursor));
            }
            Some(EditorMeta {
                file_state: FileState::Open,
                ..
            }) => {
                open_files.push(extract_path_from_uri(link));
            }
            None => {
                regular_links.push(link);
            }
        }
    }
    let mut sections: Vec<String> = Vec::new();
    if !regular_links.is_empty() {
        sections.push(render_regular_links(&regular_links));
    }
    if !focused_files.is_empty() {
        sections.push(render_focused_files(&focused_files));
    }
    if !open_files.is_empty() {
        sections.push(render_open_files(&open_files));
    }
    format!(
        "<system-reminder>\n{}\n</system-reminder>",
        sections.join("\n\n")
    )
}
fn render_focused_files(files: &[(String, CursorPosition)]) -> String {
    let mut s = String::from(
        "Below is data for the file(s) the user is currently actively looking at while making their query\n<focused_files>\n",
    );
    for (path, cursor) in files {
        s.push_str(&format!(
            "<file path=\"{path}\" cursor_line=\"{}\" cursor_column=\"{}\"/>\n",
            cursor.line, cursor.column
        ));
    }
    s.push_str("</focused_files>");
    s
}
fn render_open_files(paths: &[String]) -> String {
    let mut s = String::from(
        "Below is data for the file(s) the user has previously opened but are not currently visible to the user\n<open_files>\n",
    );
    for path in paths {
        s.push_str(&format!("<file path=\"{path}\"/>\n"));
    }
    s.push_str("</open_files>");
    s
}
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    #[test]
    fn a_backslash_home_prefix_expands_on_windows_only() {
        use std::path::Path;
        let (wd, home) = (Path::new("/work"), Path::new("/home/u"));
        let resolve =
            |windows| super::resolve_reference_path_for("~\\a.txt", wd, Some(home), windows);
        assert_eq!(resolve(true), home.join("a.txt"));
        assert_eq!(resolve(false), wd.join("~\\a.txt"));
    }

    use super::*;
    /// Assemble a `render_message` result into a flat string for test assertions.
    fn assemble(parts: (String, String), is_cursor: bool) -> String {
        let (context, query) = parts;
        if context.is_empty() {
            return query;
        }
        if is_cursor {
            format!("{context}\n\n{query}")
        } else {
            format!("{query}\n\n{context}")
        }
    }
    /// Shorthand: render and assemble for fuigo mode.
    fn render_fuigo(
        message: &str,
        embedded: Vec<String>,
        file_refs: Vec<String>,
        links: &[acp::ResourceLink],
        verbatim: bool,
    ) -> String {
        assemble(
            render_message(message.into(), embedded, file_refs, links, verbatim, false),
            false,
        )
    }
    #[test]
    fn at_tilde_resolves_to_the_home_folder() {
        let cwd = Path::new("/work/proj");
        let home = Path::new("/home/me");
        assert_eq!(
            resolve_reference_path("~/notes/a.md", cwd, Some(home)),
            PathBuf::from("/home/me/notes/a.md")
        );
        assert_eq!(
            resolve_reference_path("~", cwd, Some(home)),
            PathBuf::from("/home/me")
        );
        // No home: the token stays workspace-relative, as before
        assert_eq!(
            resolve_reference_path("~/a.md", cwd, None),
            PathBuf::from("/work/proj/~/a.md")
        );
        // Everything else is unchanged
        assert_eq!(
            resolve_reference_path("src/a.rs", cwd, Some(home)),
            PathBuf::from("/work/proj/src/a.rs")
        );
        assert_eq!(
            resolve_reference_path("/etc/hosts", cwd, Some(home)),
            PathBuf::from("/etc/hosts")
        );
        assert_eq!(
            resolve_reference_path("../x", cwd, Some(home)),
            PathBuf::from("/work/proj/../x")
        );
        assert_eq!(
            resolve_reference_path("~user/x", cwd, Some(home)),
            PathBuf::from("/work/proj/~user/x")
        );
    }

    #[test]
    fn at_bang_reaches_hidden_files_without_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        std::fs::write(cwd.join(".env"), "K=1").unwrap();
        assert_eq!(resolve_reference_path("!.env", cwd, None), cwd.join(".env"));
        assert_eq!(
            resolve_reference_path("!~/x", cwd, Some(Path::new("/h"))),
            PathBuf::from("/h/x")
        );
        // A file genuinely named with the bang wins
        std::fs::write(cwd.join("!odd"), "x").unwrap();
        assert_eq!(resolve_reference_path("!odd", cwd, None), cwd.join("!odd"));
        assert_eq!(resolve_reference_path("!", cwd, None), cwd.join("!"));
    }

    #[tokio::test]
    async fn human_prompt_expands_home_and_line_suffix_references() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("n.txt"), "one\ntwo\nthree\n").unwrap();
        let token = format!("{}/n.txt:2", home.path().display());
        let file = FileReference::parse(&token).unwrap();
        assert_eq!((file.start_line, file.end_line), (Some(2), Some(2)));
        let rendered = fuigo_workspace::file_system::render_file_reference(file, false)
            .await
            .expect("file renders");
        assert!(
            rendered.contains("2→two")
                && !rendered.contains("1→one")
                && !rendered.contains("3→three")
        );
    }

    #[test]
    fn test_collect_single_reference() {
        let tokens = collect_file_references("look at @src/main.rs please");
        assert_eq!(tokens, vec!["src/main.rs"]);
    }
    #[test]
    fn test_collect_multiple_references() {
        let tokens = collect_file_references("check @foo.rs and @bar/baz.rs");
        assert_eq!(tokens, vec!["foo.rs", "bar/baz.rs"]);
    }
    #[test]
    fn test_collect_repeated_reference_once() {
        let tokens = collect_file_references("diff @a.rs against @b.rs then @a.rs and @a.rs:1-2");
        assert_eq!(tokens, vec!["a.rs", "b.rs", "a.rs:1-2"]);
    }
    #[test]
    fn test_collect_reference_with_line_range() {
        let tokens = collect_file_references("see @lib.rs:10-20 for details");
        assert_eq!(tokens, vec!["lib.rs:10-20"]);
    }
    #[test]
    fn test_collect_no_references() {
        let tokens = collect_file_references("no file references here");
        assert!(tokens.is_empty());
    }
    #[test]
    fn test_collect_at_end_of_message() {
        let tokens = collect_file_references("check @README.md");
        assert_eq!(tokens, vec!["README.md"]);
    }
    #[test]
    fn test_collect_trailing_at_ignored() {
        let tokens = collect_file_references("trailing @");
        assert!(tokens.is_empty());
    }
    #[test]
    fn test_collect_at_with_space() {
        let tokens = collect_file_references("email me @ work");
        assert_eq!(tokens, vec!["work"]);
    }
    #[test]
    fn test_collect_adjacent_references() {
        let tokens = collect_file_references("@a.rs @b.rs");
        assert_eq!(tokens, vec!["a.rs", "b.rs"]);
    }
    #[test]
    fn test_collect_skips_email_addresses() {
        let tokens = collect_file_references("email foo@bar.com and also @src/main.rs");
        assert_eq!(tokens, vec!["src/main.rs"]);
    }
    #[test]
    fn test_collect_email_and_at_ref_with_multibyte() {
        let tokens = collect_file_references("連絡先 foo@bar.com と @src/main.rs を見て");
        assert_eq!(tokens, vec!["src/main.rs"]);
    }
    fn make_link(meta: Option<serde_json::Value>) -> acp::ResourceLink {
        let mut link = acp::ResourceLink::new("test.rs", "file:///project/test.rs");
        if let Some(m) = meta.and_then(|v| v.as_object().cloned()) {
            link = link.meta(m);
        }
        link
    }
    #[test]
    fn test_parse_editor_meta_focused_with_cursor() {
        let link = make_link(Some(serde_json::json!({
            "source": "editor",
            "fileState": "focused",
            "cursor": { "line": 10, "column": 3 }
        })));
        let meta = parse_editor_meta(&link).expect("should parse");
        assert!(matches!(
            meta.file_state,
            FileState::Focused {
                cursor: CursorPosition {
                    line: 10,
                    column: 3
                }
            }
        ));
    }
    #[test]
    fn test_parse_editor_meta_focused_without_cursor_fails() {
        let link = make_link(Some(serde_json::json!({
            "source": "editor",
            "fileState": "focused"
        })));
        assert!(parse_editor_meta(&link).is_none());
    }
    #[test]
    fn test_parse_editor_meta_open() {
        let link = make_link(Some(serde_json::json!({
            "source": "editor",
            "fileState": "open"
        })));
        let meta = parse_editor_meta(&link).expect("should parse");
        assert!(matches!(meta.file_state, FileState::Open));
    }
    #[test]
    fn test_parse_editor_meta_non_editor_source_returns_none() {
        let link = make_link(Some(serde_json::json!({
            "source": "something_else",
            "fileState": "focused"
        })));
        assert!(parse_editor_meta(&link).is_none());
    }
    #[test]
    fn test_parse_editor_meta_no_meta_returns_none() {
        let link = make_link(None);
        assert!(parse_editor_meta(&link).is_none());
    }
    #[test]
    fn test_parse_editor_meta_unknown_file_state_returns_none() {
        let link = make_link(Some(serde_json::json!({
            "source": "editor",
            "fileState": "minimized"
        })));
        assert!(parse_editor_meta(&link).is_none());
    }
    #[tokio::test]
    async fn test_runtime_control_prompt_does_not_expand_file_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("status.log"), "RUNTIME_FILE_MARKER").unwrap();
        let blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(
            "inspect @status.log and @/etc/hostname",
        ))];
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("test"),
            cwd: dir.path().display().to_string(),
        };
        let parsed = parse_prompt_with_skills(
            &blocks,
            dir.path().to_path_buf(),
            &info,
            super::super::InputAuthority::RuntimeControl,
            false,
            false,
            String::new(),
            None,
        )
        .await
        .unwrap();
        let assembled = parsed.assemble();
        assert!(!assembled.contains("RUNTIME_FILE_MARKER"), "{assembled}");
        assert!(
            !assembled.contains("<file_contents") && !assembled.contains("<attached_files>"),
            "{assembled}"
        );
    }
    /// A human-typed prompt still expands `@file` (the one authority on the allow-list).
    #[tokio::test]
    async fn test_human_prompt_still_expands_file_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("status.log"), "HUMAN_FILE_MARKER").unwrap();
        let blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(
            "inspect @status.log",
        ))];
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("test"),
            cwd: dir.path().display().to_string(),
        };
        let parsed = parse_prompt_with_skills(
            &blocks,
            dir.path().to_path_buf(),
            &info,
            super::super::InputAuthority::HumanIntent,
            false,
            false,
            String::new(),
            None,
        )
        .await
        .unwrap();
        assert!(parsed.assemble().contains("HUMAN_FILE_MARKER"));
    }
    #[tokio::test]
    async fn test_model_authored_prompt_does_not_expand_file_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.txt"), "TEXT_SECRET_MARKER").unwrap();
        std::fs::write(dir.path().join("linked-secret.txt"), "LINK_SECRET_MARKER").unwrap();
        let blocks = vec![
            acp::ContentBlock::Text(acp::TextContent::new("inspect @secret.txt")),
            acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
                "linked-secret.txt",
                "file://linked-secret.txt",
            )),
        ];
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("test"),
            cwd: dir.path().display().to_string(),
        };
        let parsed = parse_prompt_with_skills(
            &blocks,
            dir.path().to_path_buf(),
            &info,
            super::super::InputAuthority::ModelAuthoredUntrusted,
            false,
            false,
            String::new(),
            None,
        )
        .await
        .unwrap();
        let assembled = parsed.assemble();
        assert!(parsed.query.contains("inspect @secret.txt"));
        assert!(!parsed.query.contains("@linked-secret.txt"));
        assert!(assembled.contains("file://linked-secret.txt"));
        for forbidden in [
            "TEXT_SECRET_MARKER",
            "LINK_SECRET_MARKER",
            "<attached_files>",
            "<file_contents",
        ] {
            assert!(
                !assembled.contains(forbidden),
                "unexpected {forbidden}: {assembled}"
            );
        }
    }
    #[test]
    fn test_fuigo_render_plain_message() {
        let result = render_fuigo("hello", vec![], vec![], &[], false);
        assert_eq!(result, "<user_query>\nhello\n</user_query>");
    }
    #[test]
    fn test_fuigo_render_with_attachments_uses_system_reminder_wrapper() {
        let result = render_fuigo(
            "check this",
            vec!["embedded content".into()],
            vec![],
            &[],
            false,
        );
        assert!(
            result.contains("<system-reminder>"),
            "expected system-reminder wrapper, got: {result}"
        );
        assert!(result.contains("<attached_files>"));
        assert!(result.contains("embedded content"));
        assert!(
            result.starts_with("<user_query>"),
            "Fuigo should start with <user_query>, got: {result}"
        );
    }
    #[test]
    fn test_fuigo_render_user_query_first() {
        let link = acp::ResourceLink::new("doc.md", "file:///doc.md")
            .title(Some("My Doc".into()))
            .size(Some(1024));
        let result = render_fuigo("hello", vec![], vec![], &[link], false);
        let uq_pos = result.find("<user_query>").unwrap();
        let rr_pos = result.find("Referenced resources:").unwrap();
        assert!(
            uq_pos < rr_pos,
            "Fuigo: <user_query> ({uq_pos}) should come before resource links ({rr_pos})\ngot: {result}"
        );
        assert!(result.contains("<system-reminder>"));
    }
    #[test]
    fn test_fuigo_render_resource_links_use_focused_files_format() {
        let links = vec![
            acp::ResourceLink::new("main.rs", "file:///project/src/main.rs").meta(
                serde_json::json!({ "source" : "editor", "fileState" : "focused",
            "cursor" : { "line" : 42, "column" : 10 } })
                .as_object()
                .cloned(),
            ),
            acp::ResourceLink::new("Cargo.toml", "file:///project/Cargo.toml").meta(
                serde_json::json!({ "source" : "editor", "fileState" : "open" })
                    .as_object()
                    .cloned(),
            ),
        ];
        let result = render_fuigo("hello", vec![], vec![], &links, false);
        assert!(result.contains("<system-reminder>"), "got: {result}");
        assert!(result.contains("<focused_files>"), "got: {result}");
        assert!(result.contains("<open_files>"), "got: {result}");
        assert!(
            !result.contains("<open_and_recently_viewed_files>"),
            "got: {result}"
        );
    }

    /// S1.3: an ALLOW-list decides file expansion, so an authority nobody has decided about is excluded.
    #[test]
    fn s1_3_file_expansion_is_an_allow_list_only_human_intent_expands() {
        use super::super::InputAuthority::*;
        assert!(file_expansion_allowed(HumanIntent));
        assert!(!file_expansion_allowed(RuntimeControl));
        assert!(!file_expansion_allowed(ModelAuthoredUntrusted));
        assert!(!file_expansion_allowed(PeerUntrusted));
        // Adding a variant to `InputAuthority` compiles without touching `file_expansion_allowed`, and the
        // `matches!` there names only the one allowed authority, so the new variant is excluded by construction.
        // This pins the allowed set at exactly one (a human-typed prompt).
        let allowed = [
            HumanIntent,
            ModelAuthoredUntrusted,
            RuntimeControl,
            PeerUntrusted,
        ]
        .into_iter()
        .filter(|a| file_expansion_allowed(*a))
        .count();
        assert_eq!(allowed, 1);
    }
    #[tokio::test]
    async fn s1_3_peer_prompt_does_not_expand_file_references_or_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret.txt"), "TEXT_SECRET_MARKER").unwrap();
        std::fs::write(dir.path().join("linked.txt"), "LINK_SECRET_MARKER").unwrap();
        let blocks = vec![
            acp::ContentBlock::Text(acp::TextContent::new("look @secret.txt and @/etc/passwd")),
            acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
                "linked.txt",
                "file://linked.txt",
            )),
        ];
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("test"),
            cwd: dir.path().display().to_string(),
        };
        let parsed = parse_prompt_with_skills(
            &blocks,
            dir.path().to_path_buf(),
            &info,
            super::super::InputAuthority::PeerUntrusted,
            true,
            false,
            String::new(),
            None,
        )
        .await
        .unwrap();
        let assembled = parsed.assemble();
        assert!(parsed.query.contains("@secret.txt") && parsed.query.contains("@/etc/passwd"));
        for forbidden in [
            "TEXT_SECRET_MARKER",
            "LINK_SECRET_MARKER",
            "root:",
            "<attached_files>",
            "<file_contents",
        ] {
            assert!(
                !assembled.contains(forbidden),
                "unexpected {forbidden}: {assembled}"
            );
        }
    }
    /// Round 2, item 5: a peer-authority prompt cannot carry an embedded resource or an image into the turn.
    #[tokio::test]
    async fn r2_peer_prompt_drops_resource_and_image_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = vec![
            acp::ContentBlock::Text(acp::TextContent::new("hello")),
            acp::ContentBlock::Resource(acp::EmbeddedResource::new(
                acp::EmbeddedResourceResource::TextResourceContents(
                    acp::TextResourceContents::new("RESOURCE_SECRET_MARKER", "file:///x.txt"),
                ),
            )),
            acp::ContentBlock::Image(acp::ImageContent::new("aGVsbG8=", "image/png")),
        ];
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("test"),
            cwd: dir.path().display().to_string(),
        };
        let run = |authority| {
            parse_prompt_with_skills(
                &blocks,
                dir.path().to_path_buf(),
                &info,
                authority,
                true,
                false,
                String::new(),
                None,
            )
        };
        let peer = run(super::super::InputAuthority::PeerUntrusted)
            .await
            .unwrap();
        assert!(
            !peer.assemble().contains("RESOURCE_SECRET_MARKER"),
            "{}",
            peer.assemble()
        );
        assert!(peer.images.is_empty(), "no image reaches a peer turn");
        let human = run(super::super::InputAuthority::HumanIntent)
            .await
            .unwrap();
        assert!(
            human.assemble().contains("RESOURCE_SECRET_MARKER"),
            "unchanged for the user"
        );
        assert_eq!(human.images.len(), 1);
    }

    /// u50-perm witness: a Read deny or ask rule keeps an `@file` mention (and a pasted image's source) out of the
    /// prompt, with a notice; a file no rule covers still inlines.
    fn read_gate_for(dir: &Path) -> fuigo_workspace::permission::PermissionHandle {
        read_gate_with(dir, false)
    }
    fn read_gate_with(
        dir: &Path,
        always_approve: bool,
    ) -> fuigo_workspace::permission::PermissionHandle {
        use fuigo_workspace::permission::types::RuleAction;
        read_gate_rules(
            dir,
            always_approve,
            false,
            &[
                ("Read(.env)", RuleAction::Deny),
                ("Read(ask.txt)", RuleAction::Ask),
                ("Read(shot.png)", RuleAction::Deny),
                ("Read(secret.png)", RuleAction::Deny),
            ],
        )
    }
    fn read_gate_rules(
        dir: &Path,
        always_approve: bool,
        prompt_allow: bool,
        rules: &[(&str, fuigo_workspace::permission::types::RuleAction)],
    ) -> fuigo_workspace::permission::PermissionHandle {
        use fuigo_workspace::permission::rules::parse_permission_rule;
        use fuigo_workspace::permission::types::{PermissionConfig, PromptPolicy};
        let rules = rules
            .iter()
            .map(|(rule, action)| parse_permission_rule(rule, *action).unwrap())
            .collect();
        let mut config = PermissionConfig::new(rules);
        if prompt_allow {
            config.prompt_policy = PromptPolicy::Allow;
        }
        let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
        std::mem::forget(_gateway_rx);
        fuigo_workspace::permission::spawn_permission_manager(
            agent_client_protocol::SessionId::new("u50-perm"),
            fuigo_acp_lib::AcpAgentGatewaySender::new(gateway_tx),
            fuigo_paths::AbsPathBuf::new(dir.to_path_buf()).unwrap(),
            fuigo_workspace::permission::ClientType::Generic,
            Some(config),
            vec![],
            vec![],
            always_approve,
            None,
        )
        .0
    }
    /// u50-rm2 item 7: under always-approve the read_file tool reads a file an ask rule covers without a prompt, so an
    /// `@ask.txt` mention and a pasted image from such a file attach too. A deny rule still keeps them out.
    #[tokio::test(flavor = "current_thread")]
    async fn u50_rm2_always_approve_attaches_an_ask_rule_mention_and_image() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join(".env"), "DENIED_SECRET_MARKER").unwrap();
                std::fs::write(dir.path().join("ask.txt"), "ASK_FILE_MARKER").unwrap();
                let gate = read_gate_with(dir.path(), true);
                let blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(
                    "see @.env @ask.txt",
                ))];
                let info = crate::session::info::Info {
                    id: agent_client_protocol::SessionId::new("test"),
                    cwd: dir.path().display().to_string(),
                };
                let parsed = parse_prompt_with_skills(
                    &blocks,
                    dir.path().to_path_buf(),
                    &info,
                    super::super::InputAuthority::HumanIntent,
                    false,
                    false,
                    String::new(),
                    Some((&gate).into()),
                )
                .await
                .unwrap();
                let assembled = parsed.assemble();
                assert!(assembled.contains("ASK_FILE_MARKER"), "{assembled}");
                assert!(!assembled.contains("DENIED_SECRET_MARKER"), "{assembled}");
                assert_eq!(parsed.read_notices.len(), 1, "{:?}", parsed.read_notices);
                assert!(parsed.read_notices[0].contains("a Read rule denies it"));

                let image = acp::ImageContent::new("aGVsbG8=", "image/png")
                    .uri(Some("file:///session/images/1.png".to_owned()))
                    .meta(Some(
                        fuigo_shared::placeholder_images::display_number_meta_with_source(
                            1,
                            Some(&dir.path().join("ask.txt")),
                        ),
                    ));
                let mut images = vec![image];
                let (notices, _) =
                    drop_read_restricted_images(&mut images, (&gate).into(), dir.path()).await;
                assert_eq!(images.len(), 1, "{notices:?}");
                // Without always-approve the same ask keeps both out (the base behaviour).
                let asking = read_gate_for(dir.path());
                let (notices, _) =
                    drop_read_restricted_images(&mut images, (&asking).into(), dir.path()).await;
                assert!(images.is_empty(), "{notices:?}");
            })
            .await;
    }
    /// u50-rm2: an `@eN` that names nothing on disk (text such as "accessibility tree with @eN refs") attaches nothing
    /// and gives no notice, even under a Read rule that asks for everything; real denied and asked files still notify.
    #[tokio::test(flavor = "current_thread")]
    async fn u50_rm2_mention_of_a_missing_file_gives_no_notice() {
        use fuigo_workspace::permission::types::RuleAction;
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join(".env"), "DENIED_SECRET_MARKER").unwrap();
                std::fs::write(dir.path().join("ask.txt"), "ASK_SECRET_MARKER").unwrap();
                let gate = read_gate_rules(
                    dir.path(),
                    false,
                    false,
                    &[
                        ("Read(.env)", RuleAction::Deny),
                        ("Read(*)", RuleAction::Ask),
                        ("Read(eN)", RuleAction::Ask),
                    ],
                );
                // The Murage system-prompt text, verbatim, as its own block.
                let blocks = vec![
                    acp::ContentBlock::Text(acp::TextContent::new(
                        "returns its accessibility tree with @eN refs",
                    )),
                    // The other @words in Murage prompt text.
                    acp::ContentBlock::Text(acp::TextContent::new(
                        "npm install -g @oh-my-pi/pi-coding-agent; npx -y @scope/server; An @name; Use @Name; \
                         Messaged @target; by @ref; optionally with @version",
                    )),
                    acp::ContentBlock::Text(acp::TextContent::new("see @.env @ask.txt")),
                ];
                let info = crate::session::info::Info {
                    id: agent_client_protocol::SessionId::new("test"),
                    cwd: dir.path().display().to_string(),
                };
                let parsed = parse_prompt_with_skills(
                    &blocks,
                    dir.path().to_path_buf(),
                    &info,
                    super::super::InputAuthority::HumanIntent,
                    false,
                    false,
                    String::new(),
                    Some((&gate).into()),
                )
                .await
                .unwrap();
                let notices = parsed.read_notices.join("\n");
                for word in ["eN", "oh-my-pi", "scope", "name", "Name", "target", "ref", "version"] {
                    assert!(!notices.contains(&format!("/{word}")), "{word}: {notices}");
                }
                assert!(
                    notices.contains(".env was not attached: a Read rule denies it"),
                    "{notices}"
                );
                assert!(
                    notices.contains("ask.txt was not attached: a Read rule requires approval"),
                    "{notices}"
                );
                assert_eq!(parsed.read_notices.len(), 2, "{notices}");
                let assembled = parsed.assemble();
                assert!(!assembled.contains("DENIED_SECRET_MARKER"), "{assembled}");
                assert!(!assembled.contains("ASK_SECRET_MARKER"), "{assembled}");
                // Nothing is attached at all: no block names a path under the cwd.
                assert!(!assembled.contains(&dir.path().display().to_string()), "{assembled}");
            })
            .await;
    }
    async fn parse_text(
        dir: &Path,
        gate: &fuigo_workspace::permission::PermissionHandle,
        text: &str,
    ) -> ParsedPrompt {
        let blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(text))];
        let info = crate::session::info::Info {
            id: agent_client_protocol::SessionId::new("test"),
            cwd: dir.display().to_string(),
        };
        parse_prompt_with_skills(
            &blocks,
            dir.to_path_buf(),
            &info,
            super::super::InputAuthority::HumanIntent,
            false,
            false,
            String::new(),
            Some(gate.into()),
        )
        .await
        .unwrap()
    }
    /// A Read deny keeps an `@` mention and an image out in every spelling macOS accepts; another file still attaches.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "current_thread")]
    async fn macos_spellings_of_a_denied_file_are_not_attached() {
        use fuigo_workspace::permission::types::RuleAction;
        use std::os::unix::fs::MetadataExt as _;
        tokio::task::LocalSet::new()
            .run_until(async {
                let tmp = tempfile::tempdir().unwrap();
                let root = dunce::canonicalize(tmp.path()).unwrap();
                for (dir, text) in [("Secret", "DENIED_MARKER"), ("open", "OPEN_MARKER")] {
                    std::fs::create_dir(root.join(dir)).unwrap();
                    std::fs::write(root.join(dir).join("key.txt"), text).unwrap();
                }
                let rule = format!("Read({}/Secret/**)", root.display());
                let gate = read_gate_rules(&root, false, false, &[(&rule, RuleAction::Deny)]);
                let open = format!("see @{}/open/key.txt", root.display());
                let parsed = parse_text(&root, &gate, &open).await;
                assert!(parsed.assemble().contains("OPEN_MARKER"));

                let key = root.join("Secret/key.txt");
                let meta = std::fs::metadata(&key).unwrap();
                for path in [
                    format!("/System/Volumes/Data{}", key.display()),
                    format!("/.nofollow{}", key.display()),
                    format!("/.vol/{}/{}", meta.dev(), meta.ino()),
                ] {
                    if std::fs::metadata(&path).is_err() {
                        println!("skipped, this volume does not accept it: {path}");
                        continue;
                    }
                    let parsed = parse_text(&root, &gate, &format!("see @{path}")).await;
                    assert!(!parsed.assemble().contains("DENIED_MARKER"), "{path}");
                    let meta = fuigo_shared::placeholder_images::display_number_meta_with_source(
                        1,
                        Some(Path::new(&path)),
                    );
                    let image = acp::ImageContent::new("aGVsbG8=", "image/png")
                        .uri(Some("file:///session/images/1.png".to_owned()))
                        .meta(Some(meta));
                    let mut images = vec![image];
                    let (notices, _) =
                        drop_read_restricted_images(&mut images, (&gate).into(), &root).await;
                    assert!(
                        images.is_empty() && notices.len() == 1,
                        "{path}: {notices:?}"
                    );
                }
            })
            .await;
    }
    /// A whole-file mention of a huge file (sparse, 1 GiB) attaches the size stub without reading the file; a line
    /// range of it still attaches those lines.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn a_huge_file_mention_is_stubbed_unread() {
        /// The bytes this process has read so far (`rchar`), where the platform tells.
        fn bytes_read_by_process() -> Option<u64> {
            let io = std::fs::read_to_string("/proc/self/io").ok()?;
            io.lines()
                .find_map(|line| line.strip_prefix("rchar: "))?
                .trim()
                .parse()
                .ok()
        }
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let huge = std::fs::File::create(dir.path().join("huge.log")).unwrap();
                std::io::Write::write_all(&mut &huge, b"FIRST_LINE_MARKER\n").unwrap();
                huge.set_len(1 << 30).unwrap();
                let gate = read_gate_rules(dir.path(), false, true, &[]);
                let parsed = parse_text(dir.path(), &gate, "see @huge.log").await;
                let assembled = parsed.assemble();
                assert!(
                    assembled.contains(r#"skipped="true""#)
                        && !assembled.contains("FIRST_LINE_MARKER"),
                    "{assembled}"
                );
                let before = bytes_read_by_process();
                let parsed = parse_text(dir.path(), &gate, "see @huge.log:1").await;
                assert!(
                    parsed.assemble().contains("1→FIRST_LINE_MARKER"),
                    "a line range is read"
                );
                // Only up to the end line is read, not the 1 GiB file (other tests share the counter: a loose bound).
                if let (Some(before), Some(after)) = (before, bytes_read_by_process()) {
                    assert!(
                        after - before < 256 << 20,
                        "a ranged mention read {} bytes",
                        after - before
                    );
                }
            })
            .await;
    }
    /// Review L1: the allow prompt policy approves a rule-ask read without a prompt, so `@ask.txt` attaches as the
    /// read_file tool would read it; a deny rule still keeps `.env` out.
    #[tokio::test(flavor = "current_thread")]
    async fn u50_rm2_prompt_policy_allow_attaches_an_ask_rule_mention() {
        use fuigo_workspace::permission::types::RuleAction;
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join(".env"), "DENIED_SECRET_MARKER").unwrap();
                std::fs::write(dir.path().join("ask.txt"), "ASK_FILE_MARKER").unwrap();
                let rules = [
                    ("Read(.env)", RuleAction::Deny),
                    ("Read(ask.txt)", RuleAction::Ask),
                ];
                let allow = read_gate_rules(dir.path(), false, true, &rules);
                let parsed = parse_text(dir.path(), &allow, "see @.env @ask.txt").await;
                let assembled = parsed.assemble();
                assert!(assembled.contains("ASK_FILE_MARKER"), "{assembled}");
                assert!(!assembled.contains("DENIED_SECRET_MARKER"), "{assembled}");
                assert_eq!(parsed.read_notices.len(), 1, "{:?}", parsed.read_notices);
                // The ask prompt policy keeps the ask binding.
                let asking = read_gate_rules(dir.path(), false, false, &rules);
                let parsed = parse_text(dir.path(), &asking, "see @ask.txt").await;
                assert!(!parsed.assemble().contains("ASK_FILE_MARKER"));
            })
            .await;
    }
    /// Review A: a PreToolUse hook may ask on the real read_file call, so under always-approve or the allow prompt
    /// policy a rule-ask mention and image are still kept out (the hook is not run for a mention).
    #[tokio::test(flavor = "current_thread")]
    async fn u50_rm2_hook_that_may_ask_keeps_a_waived_ask() {
        use fuigo_workspace::permission::types::RuleAction;
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join(".env"), "ASK_ENV_MARKER").unwrap();
                let rules = [("Read(.env)", RuleAction::Ask)];
                for (yolo, allow) in [(true, false), (false, true)] {
                    let gate = read_gate_rules(dir.path(), yolo, allow, &rules);
                    let hooked = ReadGate {
                        handle: &gate,
                        hook_may_ask: true,
                    };
                    let blocks = vec![acp::ContentBlock::Text(acp::TextContent::new("see @.env"))];
                    let info = crate::session::info::Info {
                        id: agent_client_protocol::SessionId::new("test"),
                        cwd: dir.path().display().to_string(),
                    };
                    let parsed = parse_prompt_with_skills(
                        &blocks,
                        dir.path().to_path_buf(),
                        &info,
                        super::super::InputAuthority::HumanIntent,
                        false,
                        false,
                        String::new(),
                        Some(hooked),
                    )
                    .await
                    .unwrap();
                    assert!(
                        !parsed.assemble().contains("ASK_ENV_MARKER"),
                        "yolo {yolo} allow {allow}"
                    );
                    assert_eq!(parsed.read_notices.len(), 1, "{:?}", parsed.read_notices);
                    let image = acp::ImageContent::new("aGVsbG8=", "image/png").meta(Some(
                        fuigo_shared::placeholder_images::display_number_meta_with_source(
                            1,
                            Some(&dir.path().join(".env")),
                        ),
                    ));
                    let mut images = vec![image];
                    let _ = drop_read_restricted_images(&mut images, hooked, dir.path()).await;
                    assert!(images.is_empty(), "yolo {yolo} allow {allow}");
                    // Without a hook the same ask is waived, as the tool waives it.
                    let parsed = parse_text(dir.path(), &gate, "see @.env").await;
                    assert!(
                        parsed.assemble().contains("ASK_ENV_MARKER"),
                        "yolo {yolo} allow {allow}"
                    );
                }
            })
            .await;
    }
    /// Review H: the allow prompt policy approves a read through a link that cannot be followed (the tool does), so the
    /// mention check does not ask; always-approve still asks for it, as the tool does.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn u50_rm2_allow_policy_matches_the_tool_on_an_unresolvable_link() {
        use fuigo_workspace::permission::types::RuleAction;
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let root = dunce::canonicalize(dir.path()).unwrap();
                std::os::unix::fs::symlink(root.join("loop.txt"), root.join("dangling.txt"))
                    .unwrap();
                std::os::unix::fs::symlink(root.join("dangling.txt"), root.join("loop.txt"))
                    .unwrap();
                let rules = [("Read(.env)", RuleAction::Deny)];
                let allow = read_gate_rules(&root, false, true, &rules);
                let notice =
                    read_restricted_notice(Some((&allow).into()), Path::new("dangling.txt"), &root)
                        .await;
                assert_eq!(notice, None);
                let yolo = read_gate_rules(&root, true, false, &rules);
                let notice =
                    read_restricted_notice(Some((&yolo).into()), Path::new("dangling.txt"), &root)
                        .await;
                assert!(notice.is_some_and(|n| n.contains("symlink target could not be resolved")));
            })
            .await;
    }
    /// Review M1: a restricted mention of a path that does not exist yet attaches nothing and shows no notice, and the
    /// check still ran for it (the same mention is kept out once the file exists, with its notice).
    #[tokio::test(flavor = "current_thread")]
    async fn u50_rm2_restricted_missing_mention_is_checked_not_skipped() {
        use fuigo_workspace::permission::types::RuleAction;
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let gate = read_gate_rules(
                    dir.path(),
                    false,
                    false,
                    &[("Read(late.txt)", RuleAction::Deny)],
                );
                let parsed = parse_text(dir.path(), &gate, "see @late.txt").await;
                assert!(parsed.read_notices.is_empty(), "{:?}", parsed.read_notices);
                assert!(
                    !parsed.assemble().contains("<file_contents"),
                    "{}",
                    parsed.assemble()
                );
                std::fs::write(dir.path().join("late.txt"), "LATE_MARKER").unwrap();
                let parsed = parse_text(dir.path(), &gate, "see @late.txt").await;
                assert!(!parsed.assemble().contains("LATE_MARKER"));
                assert_eq!(parsed.read_notices.len(), 1, "{:?}", parsed.read_notices);
            })
            .await;
    }
    /// Review L2: a mention of a dangling (looping) symlink gets its notice through the whole prompt parse.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn u50_rm2_dangling_symlink_mention_gets_a_notice() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let root = dunce::canonicalize(dir.path()).unwrap();
                let gate = read_gate_for(&root);
                std::os::unix::fs::symlink(root.join("loop.txt"), root.join("dangling.txt"))
                    .unwrap();
                std::os::unix::fs::symlink(root.join("dangling.txt"), root.join("loop.txt"))
                    .unwrap();
                let parsed = parse_text(&root, &gate, "see @dangling.txt").await;
                let notices = parsed.read_notices.join("\n");
                assert_eq!(parsed.read_notices.len(), 1, "{notices}");
                assert!(
                    notices.contains("dangling.txt was not attached"),
                    "{notices}"
                );
                assert!(
                    notices.contains("symlink target could not be resolved"),
                    "{notices}"
                );
            })
            .await;
    }
    #[tokio::test(flavor = "current_thread")]
    async fn u50_perm_at_mention_honours_read_deny_and_ask_rules() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join(".env"), "DENIED_SECRET_MARKER").unwrap();
                std::fs::write(dir.path().join("ask.txt"), "ASK_SECRET_MARKER").unwrap();
                std::fs::write(dir.path().join("ok.txt"), "PLAIN_FILE_MARKER").unwrap();
                let gate = read_gate_for(dir.path());
                let blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(
                    "see @.env @ask.txt @ok.txt",
                ))];
                let info = crate::session::info::Info {
                    id: agent_client_protocol::SessionId::new("test"),
                    cwd: dir.path().display().to_string(),
                };
                let parsed = parse_prompt_with_skills(
                    &blocks,
                    dir.path().to_path_buf(),
                    &info,
                    super::super::InputAuthority::HumanIntent,
                    false,
                    false,
                    String::new(),
                    Some((&gate).into()),
                )
                .await
                .unwrap();
                let assembled = parsed.assemble();
                assert!(
                    !assembled.contains("DENIED_SECRET_MARKER"),
                    "deny rule bypassed: {assembled}"
                );
                assert!(
                    !assembled.contains("ASK_SECRET_MARKER"),
                    "ask rule bypassed: {assembled}"
                );
                assert!(
                    assembled.contains("PLAIN_FILE_MARKER"),
                    "unrestricted file must inline"
                );
                assert!(
                    parsed.query.contains("@.env"),
                    "the prompt itself is not refused"
                );
                let notices = parsed.read_notices.join("\n");
                assert!(
                    notices.contains(".env was not attached: a Read rule denies it"),
                    "{notices}"
                );
                assert!(
                    notices.contains("ask.txt was not attached: a Read rule requires approval"),
                    "{notices}"
                );
                assert_eq!(parsed.read_notices.len(), 2, "{notices}");
            })
            .await;
    }
    #[tokio::test(flavor = "current_thread")]
    async fn u50_perm_pasted_image_from_read_denied_file_is_dropped() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let gate = read_gate_for(dir.path());
                let denied = dir.path().join("shot.png");
                let allowed = dir.path().join("fine.png");
                let image = |source: &Path| {
                    acp::ImageContent::new("aGVsbG8=", "image/png")
                        .uri(Some("file:///session/images/1.png".to_owned()))
                        .meta(Some(
                            fuigo_shared::placeholder_images::display_number_meta_with_source(
                                1,
                                Some(source),
                            ),
                        ))
                };
                let mut images = vec![image(&denied), image(&allowed)];
                let (notices, _) =
                    drop_read_restricted_images(&mut images, (&gate).into(), dir.path()).await;
                assert_eq!(
                    images.len(),
                    1,
                    "the denied image is dropped, the other kept"
                );
                assert_eq!(
                    fuigo_shared::placeholder_images::image_read_path(&images[0]).as_deref(),
                    Some(allowed.as_path())
                );
                assert_eq!(notices.len(), 1, "{notices:?}");
                assert!(
                    notices[0].contains("shot.png was not attached"),
                    "{notices:?}"
                );
            })
            .await;
    }
    /// u50-perm H6 witness: a `[Image #1: <path>]` placeholder recovered from disk keeps the path it was written with, so a
    /// Read rule on that path (here a symlink to an uncovered file) still drops the image.
    /// u50-perm L1: an Ask with no rule matched (an unresolvable symlink) says so in the notice.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn u50_perm_notice_wording_when_no_rule_matched() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let root = dunce::canonicalize(dir.path()).unwrap();
                let gate = read_gate_for(&root);
                // A link loop: the target can never be resolved.
                std::os::unix::fs::symlink(root.join("loop.txt"), root.join("dangling.txt"))
                    .unwrap();
                std::os::unix::fs::symlink(root.join("dangling.txt"), root.join("loop.txt"))
                    .unwrap();
                let notice =
                    read_restricted_notice(Some((&gate).into()), Path::new("dangling.txt"), &root)
                        .await
                        .expect("an unresolvable link is not inlined");
                assert!(
                    notice.contains("symlink target could not be resolved"),
                    "{notice}"
                );
            })
            .await;
    }
    /// u50-perm r3 (Astra H): a placeholder recovered through `snap.png -> secret.png` is still dropped after the link is
    /// retargeted to `fine.png`, because the target recorded at load time is checked too.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn u50_perm_recovered_placeholder_checks_its_load_time_target() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let root = dunce::canonicalize(dir.path()).unwrap();
                let gate = read_gate_for(&root);
                let png = image::ImageBuffer::from_pixel(8, 8, image::Rgba([1u8, 2, 3, 255]));
                png.save(root.join("secret.png")).unwrap();
                png.save(root.join("fine.png")).unwrap();
                std::os::unix::fs::symlink(root.join("secret.png"), root.join("snap.png")).unwrap();
                let query = format!("look [Image #1: {}]", root.join("snap.png").display());
                let mut images = Vec::new();
                let recovered =
                    fuigo_shared::placeholder_images::recover_orphan_placeholders_with_prefixes(
                        &query,
                        &mut images,
                        std::slice::from_ref(&root),
                    );
                assert_eq!(recovered, 1, "the placeholder loads");
                std::fs::remove_file(root.join("snap.png")).unwrap();
                std::os::unix::fs::symlink(root.join("fine.png"), root.join("snap.png")).unwrap();
                let (notices, _) =
                    drop_read_restricted_images(&mut images, (&gate).into(), &root).await;
                assert!(
                    images.is_empty(),
                    "the secret bytes passed after a retarget"
                );
                assert_eq!(notices.len(), 1, "{notices:?}");
            })
            .await;
    }
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn u50_perm_recovered_placeholder_through_a_symlink_keeps_its_path() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let root = dunce::canonicalize(dir.path()).unwrap();
                let gate = read_gate_for(&root);
                let png = image::ImageBuffer::from_pixel(8, 8, image::Rgba([1u8, 2, 3, 255]));
                png.save(root.join("fine.png")).unwrap();
                std::os::unix::fs::symlink(root.join("fine.png"), root.join("shot.png")).unwrap();
                let query = format!("look [Image #1: {}]", root.join("shot.png").display());
                let mut images = Vec::new();
                let recovered =
                    fuigo_shared::placeholder_images::recover_orphan_placeholders_with_prefixes(
                        &query,
                        &mut images,
                        std::slice::from_ref(&root),
                    );
                assert_eq!(recovered, 1, "the placeholder loads");
                let (notices, _) =
                    drop_read_restricted_images(&mut images, (&gate).into(), &root).await;
                assert!(
                    images.is_empty(),
                    "Read(shot.png) deny bypassed through the symlink target"
                );
                assert_eq!(notices.len(), 1, "{notices:?}");
            })
            .await;
    }
}
