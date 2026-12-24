use super::*;

/// Safe write sinks that do not touch a real file. Exact match.
pub(crate) fn is_safe_write_sink(path: &str) -> bool {
    matches!(path, "/dev/null" | "/dev/stdout" | "/dev/stderr")
}

/// Why acceptEdits must still prompt for this edit target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtectedEditReason {
    HookRoot,
    GitHooks,
    Ssh,
    StartupFile,
    Etc,
    FuigoConfig,
    FuigoSandbox,
    ClaudeSettings,
    CursorHooks,
    /// MCP / LSP server config (`mcp.json`, `lsp.json`, `.mcp.json`, `.cursor/mcp.json`, `.claude.json`): names programs Fuigo starts.
    McpConfig,
    /// Fail-closed / unclassified sensitive path; no user copy yet.
    Sensitive,
    /// A pinned launch permission policy file (by identity): never editable by the agent, in any mode.
    LaunchPolicy,
    /// R-134: a shell command changes another session's directory under `<fuigo home>/sessions/`.
    OtherSession,
}

impl ProtectedEditReason {
    pub fn kind(self) -> &'static str {
        match self {
            Self::HookRoot => "hook_root",
            Self::GitHooks => "git_hooks",
            Self::Ssh => "ssh",
            Self::StartupFile => "startup_file",
            Self::Etc => "etc",
            Self::FuigoConfig => "fuigo_config",
            Self::FuigoSandbox => "fuigo_sandbox",
            Self::ClaudeSettings => "claude_settings",
            Self::CursorHooks => "cursor_hooks",
            Self::McpConfig => "mcp_config",
            Self::Sensitive => "sensitive",
            Self::LaunchPolicy => "launch_policy",
            Self::OtherSession => "other_session",
        }
    }

    /// W-SEC-01: the refusal where a protected edit cannot be asked (dontAsk, `alwaysAllow`, bypass without a prompt).
    pub fn refusal_text(self) -> String {
        if self == Self::Sensitive {
            return "Not run without asking: Fuigo can't tell where this command writes (an unresolved directory or \
                    path); it needs approval, which this mode can't ask for. Use a literal `cd` or an absolute path, \
                    or tell the user what you wanted to run."
                .to_owned();
        }
        let why = self.description().map_or(
            "This edit changes a protected file that can run code or change permissions later.",
            |note| note.trim_start_matches("Note: "),
        );
        format!(
            "Not run without asking: {why} Tell the user which file you wanted to change and why; they can make the \
             change themselves or allow it at a prompt."
        )
    }

    pub fn description(self) -> Option<&'static str> {
        match self {
            Self::HookRoot => Some(
                "Note: This edit contains changes to hooks, which can be executed as code on later sessions without a separate execution approval.",
            ),
            Self::GitHooks => Some(
                "Note: This edit contains changes to Git hooks, which can run automatically on commit, push, or other Git actions without a separate execution approval.",
            ),
            Self::Ssh => Some(
                "Note: This edit contains changes under `.ssh`, which can affect credentials and authentication for future sessions.",
            ),
            Self::StartupFile => Some(
                "Note: This edit contains changes to a shell startup file, which can run automatically in future terminals without a separate execution approval.",
            ),
            Self::Etc => Some(
                "Note: This edit contains changes under `/etc`, which is system configuration and can affect this machine beyond the current project.",
            ),
            Self::FuigoConfig => Some(
                "Note: This edit contains changes to Fuigo config, which can alter permissions, tools, and other behavior in later sessions.",
            ),
            Self::FuigoSandbox => Some(
                "Note: This edit contains changes to the Fuigo sandbox config, which can loosen filesystem and network restrictions on commands.",
            ),
            Self::ClaudeSettings => Some(
                "Note: This edit contains changes to Claude-compatible settings, which can install hooks or change permission mode without a separate execution approval.",
            ),
            Self::CursorHooks => Some(
                "Note: This edit contains changes to Cursor hooks, which can run automatically in later sessions without a separate execution approval.",
            ),
            Self::McpConfig => Some(
                "Note: This edit contains changes to MCP or language-server config, which can start new programs in later sessions without a separate execution approval.",
            ),
            Self::Sensitive => None,
            Self::LaunchPolicy => Some(
                "Note: This edit targets the launch permission policy file, which the agent may not change.",
            ),
            Self::OtherSession => Some(
                "Note: This command changes another Fuigo session's files, which can change that session's permissions or history.",
            ),
        }
    }
}

/// ACP `_meta` payload for protected-edit prompts (pager reads this for description).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtectedEditPermission {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl ProtectedEditPermission {
    pub fn from_reason(reason: ProtectedEditReason) -> Self {
        Self {
            kind: reason.kind().to_owned(),
            description: reason.description().map(str::to_owned),
        }
    }
}

/// Whether an already-resolved direct edit target needs confirmation, and why.
///
/// The caller uses the edit tools' shared model-path resolver first.
/// This helper preserves its uncollapsed components for physical symlink and `..` resolution.
/// It also checks a separate lexical normalization for traversal aliases.
/// The reason for several targets: a pinned launch policy file ([`ProtectedEditReason::LaunchPolicy`], a hard refusal)
/// dominates every other reason; otherwise the first target's reason, as before. With no policy file pinned this stops
/// at the first protected target, so the unset path evaluates exactly what it did.
pub(crate) fn strongest_protection(
    reasons: impl IntoIterator<Item = Option<ProtectedEditReason>>,
) -> Option<ProtectedEditReason> {
    let mut first = None;
    for reason in reasons.into_iter().flatten() {
        if reason == ProtectedEditReason::LaunchPolicy {
            return Some(reason);
        }
        if first.is_none() {
            first = Some(reason);
            if !crate::permission::launch_policy::any_pins() {
                break;
            }
        }
    }
    first
}

pub(crate) fn edit_target_protection(path: &Path) -> Option<ProtectedEditReason> {
    edit_target_floor(path).or_else(|| {
        // Peer guard (S6.4): while a peer-influenced session's shell command is judged, the extended protected set
        // (instruction files, rule dirs, git config, session store) joins the floor for every shell write form.
        PEER_EXTENDED_SET
            .with(std::cell::Cell::get)
            .then(|| crate::permission::peer_guard::is_peer_protected_path_extension(path))
            .filter(|hit| *hit)
            .map(|_| ProtectedEditReason::Sensitive)
    })
}

/// R-46(2): the floor for a file-tool edit (Edit, Write, `apply_patch`): [`edit_target_protection`] plus a repository's
/// git config files (`.git/config`, submodule configs, `config.worktree`), by spelling or after symlinks (`core.hooksPath` and `core.fsmonitor` run code). Not the shell floor,
/// so `git config` and `git remote add` keep working under always-approve, as upstream.
pub(crate) fn file_edit_protection(path: &Path) -> Option<ProtectedEditReason> {
    // `.git/config`, a submodule's `.git/modules/**/config`, and `config.worktree` in any git directory (read under
    // `extensions.worktreeConfig`).
    let git_config = |p: &Path| {
        let names: Vec<&std::ffi::OsStr> = p.components().map(|c| c.as_os_str()).collect();
        let Some((file, dirs)) = names.split_last() else {
            return false;
        };
        let is = |name: &std::ffi::OsStr, want: &str| name.eq_ignore_ascii_case(want);
        (is(file, "config")
            && (dirs.last().is_some_and(|d| is(d, ".git"))
                || dirs
                    .windows(2)
                    .any(|w| is(w[0], ".git") && is(w[1], "modules"))))
            || (is(file, "config.worktree") && dirs.iter().any(|d| is(d, ".git")))
    };
    edit_target_protection(path).or_else(|| {
        (git_config(&fuigo_paths::normalize_lexically(path))
            || resolve_following_symlinks(path).is_some_and(|r| git_config(&r))
            || fuigo_tools::util::path_match::system_names(path)
                .iter()
                .any(|n| git_config(n)))
        .then_some(ProtectedEditReason::GitHooks)
    })
}

/// Peer scope: a glob word, or an unquoted brace expansion (`{a,b}`, `{m..m}`), cannot be pinned to the name it makes.
pub(super) fn peer_unpinnable_word(word: &str) -> bool {
    word.contains(['*', '?', '['])
        || (word.contains('{') && (word.contains(',') || word.contains("..")))
}

thread_local! {
    /// Set only inside [`with_peer_extended_set`] (synchronous, same thread); never set on the ordinary permission path.
    static PEER_EXTENDED_SET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the peer-extended set is active on this thread (inside [`with_peer_extended_set`]).
pub(crate) fn peer_extended_set_active() -> bool {
    PEER_EXTENDED_SET.with(std::cell::Cell::get)
}

/// [`protected_edit_reason`] for an already-normalized path, plus the extended set inside the peer scope (lexical only).
pub(super) fn scoped_protected_reason(path: &Path) -> Option<ProtectedEditReason> {
    protected_edit_reason(path).or_else(|| {
        (peer_extended_set_active()
            && crate::permission::peer_guard::is_peer_protected_lexical(path))
        .then_some(ProtectedEditReason::Sensitive)
    })
}

/// Inside the peer scope: a destination directory that is itself `.claude`/`.fuigo`/`.cursor` (S6.4).
pub(super) fn peer_container_destination(dir: &Path) -> Option<ProtectedEditReason> {
    (peer_extended_set_active() && crate::permission::peer_guard::is_peer_bare_container(dir))
        .then_some(ProtectedEditReason::Sensitive)
}

/// Run `f` with the peer-extended protected set added to [`edit_target_protection`].
pub(crate) fn with_peer_extended_set<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            PEER_EXTENDED_SET.with(|c| c.set(self.0));
        }
    }
    let _reset = Reset(PEER_EXTENDED_SET.with(|c| c.replace(true)));
    f()
}

pub(super) fn edit_target_floor(path: &Path) -> Option<ProtectedEditReason> {
    if !path.is_absolute() {
        return Some(ProtectedEditReason::Sensitive);
    }
    // 1.0.36 item a: a pinned launch policy file, by path or identity (hard links and other names count).
    if crate::permission::launch_policy::is_pinned_policy_file(path) {
        return Some(ProtectedEditReason::LaunchPolicy);
    }
    let lexical = fuigo_paths::normalize_lexically(path);
    if let Some(reason) = protected_edit_reason(&lexical) {
        return Some(reason);
    }
    let hook_folders = registered_hook_folders(fuigo_config::user_fuigo_home().as_deref());
    let in_hook_folder = |p: &Path| hook_folders.iter().any(|dir| p.starts_with(dir));
    if in_hook_folder(&lexical) {
        return Some(ProtectedEditReason::HookRoot);
    }
    let Some(resolved) = resolve_following_symlinks(path) else {
        return Some(ProtectedEditReason::Sensitive);
    };
    for resolved in
        std::iter::once(resolved).chain(fuigo_tools::util::path_match::system_names(path))
    {
        if let Some(reason) = protected_edit_reason(&resolved) {
            return Some(reason);
        }
        if in_hook_folder(&resolved) {
            return Some(ProtectedEditReason::HookRoot);
        }
        // u35 t1 (Grok d2 H3, Astra d2 M5): the files that decide folder trust, by physical path AND file identity, so a
        // hard link or another name for the store, the user config or the worktree registry is protected as itself.
        if crate::folder_trust::is_trust_input(&resolved) {
            return Some(ProtectedEditReason::FuigoConfig);
        }
        if resolved_path_is_within_root(&resolved, Path::new("/etc")) {
            return Some(ProtectedEditReason::Sensitive);
        }
    }
    None
}

/// Whether the (absolute) `path` is a protected edit target by its lexical form alone: no filesystem access, so a
/// large tree listing can be judged cheaply (P166 r13B).
pub(crate) fn lexical_path_is_protected(path: &Path) -> bool {
    protected_edit_reason(&fuigo_paths::normalize_lexically(path)).is_some()
}

pub(super) fn protected_edit_reason(path: &Path) -> Option<ProtectedEditReason> {
    let components: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let string_components: Vec<&str> = components.iter().map(String::as_str).collect();
    let file = string_components.last().copied().unwrap_or("");
    const STARTUP_FILES: &[&str] = &[
        ".bashrc",
        ".bash_profile",
        ".bash_login",
        ".bash_logout",
        ".profile",
        ".zshrc",
        ".zshenv",
        ".zprofile",
        ".zlogin",
        ".zlogout",
        ".kshrc",
        ".cshrc",
        ".tcshrc",
        ".login",
        ".logout",
        ".inputrc",
        ".xprofile",
    ];

    if protected_fuigo_hook_root(path, &string_components) {
        return Some(ProtectedEditReason::HookRoot);
    }
    if string_components.ends_with(&[".claude", "settings.json"])
        || string_components.ends_with(&[".claude", "settings.local.json"])
    {
        return Some(ProtectedEditReason::ClaudeSettings);
    }
    if string_components.ends_with(&[".cursor", "hooks.json"]) {
        return Some(ProtectedEditReason::CursorHooks);
    }
    if protected_vendor_mcp_config(&string_components) {
        return Some(ProtectedEditReason::McpConfig);
    }
    if protected_git_hooks_path(&string_components) {
        return Some(ProtectedEditReason::GitHooks);
    }
    if string_components.contains(&".ssh") {
        return Some(ProtectedEditReason::Ssh);
    }
    if STARTUP_FILES.contains(&file) {
        return Some(ProtectedEditReason::StartupFile);
    }
    if let Some(reason) = protected_fuigo_config_file(path, &string_components) {
        return Some(reason);
    }
    if let Some(reason) = protected_agent_definition(
        path,
        &string_components,
        fuigo_config::user_fuigo_home().as_deref(),
    ) {
        return Some(reason);
    }
    if let Some(reason) = protected_plugin_tree(
        path,
        &string_components,
        fuigo_config::user_fuigo_home().as_deref(),
    ) {
        return Some(reason);
    }
    if let Some(reason) = protected_container_dir(
        path,
        &string_components,
        fuigo_config::user_fuigo_home().as_deref(),
    ) {
        return Some(reason);
    }
    if path == Path::new("/etc") || path.starts_with(Path::new("/etc")) {
        return Some(ProtectedEditReason::Etc);
    }
    None
}

/// Fuigo config files that alter permissions or sandbox restrictions; a silent edit would let the agent loosen its own guardrails.
/// Matched directly inside any `.fuigo` dir (user-global default and workspace overlays) and directly under a custom `$FUIGO_HOME`.
/// A custom home has no `.fuigo` component, so the component match alone cannot see it.
pub(super) fn protected_fuigo_config_file(
    path: &Path,
    components: &[&str],
) -> Option<ProtectedEditReason> {
    protected_fuigo_config_file_with_home(
        path,
        components,
        fuigo_config::user_fuigo_home().as_deref(),
    )
}

pub(super) fn protected_fuigo_config_file_with_home(
    path: &Path,
    components: &[&str],
    user_fuigo_home: Option<&Path>,
) -> Option<ProtectedEditReason> {
    let file = components.last().copied()?;
    let n = components.len();
    use fuigo_sandbox::command::protected::{DAEMON_SETTINGS_FILENAME, GLOBAL_GRANTS_FILENAME};
    // Per-session grant stores: `{home}/sessions/<scope>/permission.toml` or `permission_<client>.toml` (permission/state.rs),
    // and the session's sandbox grants. Editing one grants the agent its own approvals.
    let sandbox_grants = file == GLOBAL_GRANTS_FILENAME;
    if (file == "permission.toml"
        || (file.starts_with("permission_") && file.ends_with(".toml"))
        || sandbox_grants)
        && n >= 3
        && components.get(n - 3) == Some(&"sessions")
    {
        let in_dot_fuigo = n >= 4 && components.get(n - 4) == Some(&".fuigo");
        let in_fuigo_home = || {
            fuigo_home_matches(user_fuigo_home, |home| {
                path.parent()
                    .and_then(Path::parent)
                    .is_some_and(|sessions| sessions == fuigo_config::sessions_root_in(home))
            })
        };
        let reason = if sandbox_grants {
            ProtectedEditReason::FuigoSandbox
        } else {
            ProtectedEditReason::FuigoConfig
        };
        return (in_dot_fuigo || in_fuigo_home()).then_some(reason);
    }
    // u35 t1: the folder-trust store and the worktree registry (whose records give a worktree its trust key) decide
    // folder trust: an edit is a trust grant. The registry's per-host variant on a network mount is
    // `worktrees.h-<host>.db`; its sidecars are `-wal`, `-shm` and `-journal`.
    // The user's `workspaced.toml` holds their `[sandbox] mode`: an edit can switch the sandbox off. A folder's own copy
    // may only tighten the mode, so it stays editable.
    if file == DAEMON_SETTINGS_FILENAME {
        return fuigo_home_matches(user_fuigo_home, |home| path.parent() == Some(home))
            .then_some(ProtectedEditReason::FuigoSandbox);
    }
    let worktree_registry = file.starts_with("worktrees.")
        && [".db", ".db-wal", ".db-shm", ".db-journal"]
            .iter()
            .any(|ext| file.ends_with(ext));
    let reason = match file {
        fuigo_config::USER_CONFIG_FILENAME
        | fuigo_config::MANAGED_CONFIG_FILENAME
        | fuigo_config::REQUIREMENTS_FILENAME
        | fuigo_config::TRUSTED_FOLDERS_FILENAME => ProtectedEditReason::FuigoConfig,
        _ if worktree_registry => ProtectedEditReason::FuigoConfig,
        // Spawn configs: `lsp.json` starts language servers at the next load; `mcp.json` is the upstream daemon's MCP list.
        "mcp.json" | "lsp.json" => ProtectedEditReason::McpConfig,
        // The approved MCP definitions: an edit approves a server it names.
        fuigo_config::MCP_APPROVALS_FILENAME => ProtectedEditReason::McpConfig,
        // The hooks the user turned off: an edit turns one back on.
        "disabled-hooks" => ProtectedEditReason::HookRoot,
        fuigo_config::SANDBOX_CONFIG_FILENAME | GLOBAL_GRANTS_FILENAME => {
            ProtectedEditReason::FuigoSandbox
        }
        _ => return None,
    };
    let in_dot_fuigo = n >= 2 && components.get(n - 2) == Some(&".fuigo");
    let in_fuigo_home = || fuigo_home_matches(user_fuigo_home, |home| path.parent() == Some(home));
    (in_dot_fuigo || in_fuigo_home()).then_some(reason)
}

/// R-134 (SEC/SESSFENCE): a shell command that writes, renames, moves, copies onto or deletes a path under
/// `<fuigo home>/sessions/` outside the session's own directory (the `session_cwd` bucket, the one the sandbox leaves
/// writable). Sources and destinations both count: every determinate effect of the S1 pass (globs as their parent,
/// relative paths after literal `cd`s, links made on the line), judged as spelled and as the kernel reaches it.
/// Shell only: the edit tools and Fuigo's own session writes never come here.
pub(crate) fn other_session_write(
    cmd: &str,
    exec_dir: &Path,
    session_cwd: &Path,
) -> Option<ProtectedEditReason> {
    other_session_write_with_home(
        cmd,
        exec_dir,
        session_cwd,
        fuigo_config::user_fuigo_home().as_deref(),
    )
}

pub(crate) fn other_session_write_with_home(
    cmd: &str,
    exec_dir: &Path,
    session_cwd: &Path,
    user_fuigo_home: Option<&Path>,
) -> Option<ProtectedEditReason> {
    // R-141(5): APFS and NTFS fold case, so `SESSIONS` is the sessions folder there.
    let fold = cfg!(any(target_os = "macos", windows));
    other_session_write_folded(cmd, exec_dir, session_cwd, user_fuigo_home, fold)
}

/// `path` below `root`, component by component (ASCII case folded when `fold`): the components left after the root.
fn below<'a>(path: &'a Path, root: &Path, fold: bool) -> Option<std::path::Components<'a>> {
    let mut rest = path.components();
    for want in root.components() {
        let got = rest.next()?;
        let same = if fold {
            got.as_os_str().eq_ignore_ascii_case(want.as_os_str())
        } else {
            got == want
        };
        if !same {
            return None;
        }
    }
    Some(rest)
}

pub(crate) fn other_session_write_folded(
    cmd: &str,
    exec_dir: &Path,
    session_cwd: &Path,
    user_fuigo_home: Option<&Path>,
    fold: bool,
) -> Option<ProtectedEditReason> {
    // R-141(3): no resolvable home is the default home, never no fence.
    let fuigo_home =
        user_fuigo_home.map_or_else(fuigo_config::default_fuigo_home, Path::to_path_buf);
    // Every spelling of the sessions root: under the home as spelled and resolved, and the root itself resolved.
    let lexical_home = fuigo_paths::normalize_lexically(&fuigo_home);
    let homes: Vec<std::path::PathBuf> = std::iter::once(lexical_home.clone())
        .chain(resolve_following_symlinks(&lexical_home))
        .chain(fuigo_tools::util::path_match::system_names(&lexical_home))
        .collect();
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    for home in &homes {
        let sessions = fuigo_config::sessions_root_in(home);
        roots.extend(resolve_following_symlinks(&sessions));
        roots.extend(fuigo_tools::util::path_match::system_names(&sessions));
        roots.push(sessions);
    }
    let own = fuigo_config::encode_cwd_dirname(&fuigo_paths::path_key(session_cwd));
    let own = std::ffi::OsStr::new(&own);
    // The same `~` the S1 guard expands (`GuardEnv::for_session`). With no `HOME` here the shell still has one (Git Bash
    // sets it from the profile directory), so the user's home stands in.
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(fuigo_dirs::home_dir);
    // `ancestor`: renaming or deleting the sessions tree or a folder above it moves every session with it, and a write
    // through a glob at or above it can land in any session (R-141(2)).
    let hit_by = |path: &Path, ancestor: bool| {
        roots.iter().any(|root| {
            (ancestor && below(root, path, fold).is_some())
                || below(path, root, fold).is_some_and(|mut rest| {
                    rest.next().is_none_or(|bucket| {
                        let bucket = bucket.as_os_str();
                        !if fold {
                            bucket.eq_ignore_ascii_case(own)
                        } else {
                            bucket == own
                        }
                    })
                })
        })
    };
    let hit = |path: &Path, ancestor: bool| {
        hit_by(path, ancestor)
            || fuigo_tools::util::path_match::system_names(path)
                .iter()
                .any(|named| hit_by(named, ancestor))
    };
    // R-141(3) / R-145(3): a target the shell computes at run time asks only when its text names the fuigo home, never
    // on the bare word `sessions` (a project `app/sessions/` folder is an ordinary folder).
    let names_home = |text: &str| {
        let case = |s: &str| {
            if fold {
                s.to_ascii_lowercase()
            } else {
                s.to_owned()
            }
        };
        let text = case(text);
        ["FUIGO_HOME", "~/.fuigo", "HOME/.fuigo", "HOME}/.fuigo"]
            .map(str::to_owned)
            .into_iter()
            .chain(homes.iter().map(|h| h.to_string_lossy().into_owned()))
            .any(|marker| text.contains(&case(&marker)))
    };
    // S1 keeps no text for a computed word (`"$FUIGO_HOME/x"`), so the command's computed words stand in for it.
    let computed_word_names_home = || {
        // R-147(2): a `for` list stands in for its loop variable (`for d in ~/.fuigo/sessions/*/; do rm -rf "$d"`).
        // R-148 follow-up: so does a `read` loop's input, wherever it is spelled (`ls ~/.fuigo/sessions | while read d`,
        // `while read d; do ...; done < <(ls -d ~/.fuigo/sessions/*)`).
        // Only the loop's own input counts: a redirect source (`< path`, `< <(...)`) or a pipe source before the `read`.
        let is_read = |word: &str| word.trim_end_matches(';') == "read";
        let reads = cmd.split_whitespace().any(is_read) && {
            let piped = cmd
                .split('|')
                .take_while(|seg| !seg.split_whitespace().any(is_read))
                .any(names_home);
            piped
                || cmd.match_indices('<').any(|(i, _)| {
                    let rest = cmd[i + 1..].trim_start_matches(['<', ' ']);
                    let end = if rest.starts_with('(') {
                        rest.find(')')
                    } else {
                        rest.find(char::is_whitespace)
                    };
                    names_home(&rest[..end.unwrap_or(rest.len())])
                })
        };
        let mut listing = false;
        reads
            || cmd.split_whitespace().any(|word| {
                match word {
                    "for" => listing = true,
                    "do" => listing = false,
                    _ => {}
                }
                (listing || word.contains(['$', '`'])) && names_home(word)
            })
    };
    session_fence_effects(cmd, exec_dir, home.as_deref())
        .iter()
        .any(|effect| match effect.kind {
            EffectKind::Unparsed | EffectKind::Rebind => false,
            // A globbed target is judged by its literal parent (below), and R-145(3) a pinned (absolute, literal) one as
            // the path it is (a fence-only effect); only a computed one is looked at as text here.
            EffectKind::Indeterminate => {
                let text = effect.path.to_string_lossy();
                let pinned = effect.path.is_absolute() && !text.contains(['$', '`']);
                !pinned
                    && !text.contains(['*', '?', '['])
                    && (names_home(&text)
                        || computed_word_names_home()
                        // R-148: a computed target in a directory under the sessions root outside the own folder.
                        || effect.run_in.iter().any(|dir| {
                            hit(&fuigo_paths::normalize_lexically(dir), false)
                                || hit(&reach(dir, true, &effect.links).path, false)
                        }))
            }
            _ => {
                let modes: &[bool] = match effect.fin {
                    Final::Entry => &[false],
                    Final::Follow => &[true],
                    Final::Both => &[false, true],
                };
                // R-141(2): a glob in a folder name is cut at its first globbed component.
                let at = effect
                    .path
                    .components()
                    .position(|c| c.as_os_str().to_string_lossy().contains(['*', '?', '[']));
                let path: std::path::PathBuf = match at {
                    Some(at) => effect.path.components().take(at).collect(),
                    None => effect.path.clone(),
                };
                let ancestor = effect.kind == EffectKind::Remove || effect.wide || at.is_some();
                hit(&fuigo_paths::normalize_lexically(&path), ancestor)
                    || modes
                        .iter()
                        .any(|&follow| hit(&reach(&path, follow, &effect.links).path, ancestor))
            }
        })
        .then_some(ProtectedEditReason::OtherSession)
}

/// P166/S5: directories that hold protected files, as a write TARGET (`cp -r x ~/.fuigo`, `mv cfg .cursor`, `mkdir .claude`).
/// A copy or move into one can create any protected file inside it, which no file-name check sees.
/// `.fuigo` and `$FUIGO_HOME` hold config, hooks, spawn configs and the grant stores (`sessions/<scope>/permission*.toml`);
/// `.cursor` holds `mcp.json` and `hooks.json`; `.claude` holds `settings*.json`.
pub(super) fn protected_container_dir(
    path: &Path,
    components: &[&str],
    user_fuigo_home: Option<&Path>,
) -> Option<ProtectedEditReason> {
    let n = components.len();
    match components.last().copied()? {
        ".fuigo" => return Some(ProtectedEditReason::FuigoConfig),
        ".cursor" => return Some(ProtectedEditReason::McpConfig),
        ".claude" => return Some(ProtectedEditReason::ClaudeSettings),
        _ => {}
    }
    let at = |i: usize| n.checked_sub(i).and_then(|i| components.get(i)).copied();
    // `.fuigo/sessions` and `.fuigo/sessions/<scope>`.
    let dot_fuigo_sessions = (at(2) == Some(".fuigo") && at(1) == Some("sessions"))
        || (at(3) == Some(".fuigo") && at(2) == Some("sessions"));
    let fuigo_home_tree = || {
        fuigo_home_matches(user_fuigo_home, |home| {
            let sessions = fuigo_config::sessions_root_in(home);
            path == home || path == sessions || path.parent() == Some(sessions.as_path())
        })
    };
    (dot_fuigo_sessions || fuigo_home_tree()).then_some(ProtectedEditReason::FuigoConfig)
}

/// Subagent definition dirs (`fuigo-agent/src/discovery.rs`): `.claude/agents`, `.fuigo/agents`, `.fuigo/bundled/agents`,
/// and the same under a custom `$FUIGO_HOME`. A definition's front matter can set `permissionMode: bypassPermissions` or
/// carry a `hooks:` block, so a silent write followed by a spawn runs with always-approve.
pub(super) fn protected_agent_definition(
    path: &Path,
    components: &[&str],
    user_fuigo_home: Option<&Path>,
) -> Option<ProtectedEditReason> {
    if components.windows(2).any(|w| w == [".claude", "agents"]) {
        return Some(ProtectedEditReason::ClaudeSettings);
    }
    let dot_fuigo = components.windows(2).any(|w| w == [".fuigo", "agents"])
        || components
            .windows(3)
            .any(|w| w == [".fuigo", "bundled", "agents"]);
    let home = || {
        fuigo_home_matches(user_fuigo_home, |home| {
            path.starts_with(home.join("agents"))
                || path.starts_with(home.join("bundled").join("agents"))
        })
    };
    (dot_fuigo || home()).then_some(ProtectedEditReason::FuigoConfig)
}

/// Plugin trees (`fuigo-agent/src/plugins/discovery.rs`): `.fuigo/plugins` and `.claude/plugins` (project and user), and
/// `plugins` / `installed-plugins` under the Fuigo home. A plugin's hooks file, MCP list and scripts run as code.
pub(super) fn protected_plugin_tree(
    path: &Path,
    components: &[&str],
    user_fuigo_home: Option<&Path>,
) -> Option<ProtectedEditReason> {
    const HOME_DIRS: [&str; 2] = ["plugins", "installed-plugins"];
    let dotted = components
        .windows(2)
        .any(|w| w == [".claude", "plugins"] || (w[0] == ".fuigo" && HOME_DIRS.contains(&w[1])));
    let home = || {
        fuigo_home_matches(user_fuigo_home, |home| {
            HOME_DIRS.iter().any(|dir| path.starts_with(home.join(dir)))
        })
    };
    (dotted || home()).then_some(ProtectedEditReason::HookRoot)
}

/// The folders listed in `<fuigo home>/hooks-paths`, as written and resolved: their hook files run on the next session
/// start. This reads that file, so it is judged in the edit floor, not in the lexical check a tree listing uses.
fn registered_hook_folders(user_fuigo_home: Option<&Path>) -> Vec<std::path::PathBuf> {
    if user_fuigo_home.is_none() {
        return Vec::new();
    }
    let Ok(sources) = fuigo_config::resolve_global_hook_sources(user_fuigo_home, false) else {
        return Vec::new();
    };
    sources
        .sources
        .iter()
        .filter(|s| s.kind == fuigo_config::GlobalHookSourceKind::ConfiguredSource)
        .flat_map(|s| {
            let dir = fuigo_paths::normalize_lexically(&s.path);
            let resolved = resolve_following_symlinks(&dir);
            std::iter::once(dir).chain(resolved)
        })
        .collect()
}

/// Vendor MCP server lists Fuigo loads and hot-reloads: project `.mcp.json` (repo root to cwd), `.cursor/mcp.json`
/// (project and home), and `.claude.json` (the config watcher reloads MCP from it). A new entry starts a program.
pub(super) fn protected_vendor_mcp_config(components: &[&str]) -> bool {
    matches!(
        components.last().copied(),
        Some(".mcp.json" | ".claude.json")
    ) || components.ends_with(&[".cursor", "mcp.json"])
}

/// True when `pred` holds for the user fuigo home in its lexical, its physically-resolved or (macOS) a system-name form.
/// Both forms are checked because callers hold a lexical and a resolved candidate path, and the home itself may sit behind a symlink.
/// The comparison is byte-exact (no case folding), like every other resolved-path check in this module.
pub(crate) fn fuigo_home_matches(home: Option<&Path>, pred: impl Fn(&Path) -> bool) -> bool {
    home.is_some_and(|home| {
        let lexical = fuigo_paths::normalize_lexically(home);
        pred(&lexical)
            || resolve_following_symlinks(&lexical).is_some_and(|resolved| pred(&resolved))
            || fuigo_tools::util::path_match::system_names(&lexical)
                .iter()
                .any(|named| pred(named))
    })
}

pub(super) fn path_is_under_user_fuigo_hook_root(path: &Path, fuigo_home: &Path) -> bool {
    path.starts_with(fuigo_home.join("hooks")) || path == fuigo_home.join("hooks-paths")
}

pub(super) fn protected_fuigo_hook_root(path: &Path, components: &[&str]) -> bool {
    components
        .windows(2)
        .any(|pair| pair == [".fuigo", "hooks"])
        || components.ends_with(&[".fuigo", "hooks-paths"])
        || fuigo_home_matches(fuigo_config::user_fuigo_home().as_deref(), |home| {
            path_is_under_user_fuigo_hook_root(path, home)
        })
}

pub(super) fn protected_git_hooks_path(components: &[&str]) -> bool {
    // u35 t1 (design d2 §2.3): `.git/worktrees/<id>/gitdir` is a linked worktree's backlink, which decides its trust key.
    components
        .windows(2)
        .any(|pair| pair == [".git", "hooks"] || pair == [".git", "worktrees"])
        || components.iter().enumerate().any(|(git, component)| {
            *component == ".git"
                && components.get(git + 1) == Some(&"modules")
                && components[git + 2..]
                    .iter()
                    .skip(1)
                    .any(|component| *component == "hooks")
        })
}

/// `resolved_path` is already physical; resolve `root` so platform aliases such as macOS `/etc -> /private/etc` compare in the same namespace.
/// Resolution failure is conservative: the caller then requires confirmation.
pub(super) fn resolved_path_is_within_root(resolved_path: &Path, root: &Path) -> bool {
    resolve_following_symlinks(root)
        .map(|resolved_root| resolved_path.starts_with(resolved_root))
        .unwrap_or(true)
}
