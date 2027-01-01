//! In-app how-to documentation data (embedded markdown).
//!
//! Single source of truth: two static arrays (`USER_GUIDE`, `REFERENCE_DOCS`) hold every doc.
//! All lookups are zero-allocation; `DocEntry` exists only for backward compatibility with the TUI doc picker.

/// A compile-time document entry. All fields are `&'static str`.
#[derive(Debug)]
pub struct Doc {
    pub filename: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub content: &'static str,
}

/// Owned variant for the TUI doc picker (backward compat).
#[derive(Debug, Clone)]
pub struct DocEntry {
    pub title: String,
    pub description: String,
    /// Embedded markdown content.
    pub content: &'static str,
}

impl From<&Doc> for DocEntry {
    fn from(d: &Doc) -> Self {
        Self {
            title: d.title.into(),
            description: d.description.into(),
            content: d.content,
        }
    }
}

// ── Static doc tables ────────────────────────────────────────────────────────

macro_rules! guide {
    ($file:literal, $title:literal, $desc:literal) => {
        Doc {
            filename: $file,
            title: $title,
            description: $desc,
            content: include_str!(concat!("../docs/user-guide/", $file)),
        }
    };
}

pub static USER_GUIDE: &[Doc] = &[
    guide!(
        "01-getting-started.md",
        "Getting Started",
        "Installation, first launch, and basic interaction"
    ),
    guide!(
        "02-authentication.md",
        "Authentication",
        "Browser login, API keys, OIDC, external auth providers"
    ),
    guide!(
        "03-keyboard-shortcuts.md",
        "Keyboard Shortcuts",
        "Complete reference for all TUI key bindings"
    ),
    guide!(
        "04-slash-commands.md",
        "Slash Commands",
        "All / commands, including goals, research, and workflow management"
    ),
    guide!(
        "05-configuration.md",
        "Configuration",
        "config.toml, pager.toml, environment variables, file locations"
    ),
    guide!(
        "06-theming.md",
        "Theming and Appearance",
        "Themes, color support, pager.toml customization"
    ),
    guide!(
        "07-mcp-servers.md",
        "MCP Servers",
        "Setting up external tool integrations via MCP"
    ),
    guide!(
        "08-skills.md",
        "Skills",
        "Creating and using reusable prompt packages"
    ),
    guide!(
        "09-plugins.md",
        "Plugins and Marketplace",
        "Installing, managing, and creating plugin packages"
    ),
    guide!(
        "10-hooks.md",
        "Hooks",
        "Project lifecycle scripts for pre/post tool-use events"
    ),
    guide!(
        "11-custom-models.md",
        "Custom Models",
        "BYOK, Ollama, OpenAI-compatible endpoints"
    ),
    guide!(
        "12-project-rules.md",
        "Project Rules (AGENTS.md)",
        "Per-directory instructions and precedence rules"
    ),
    guide!(
        "13-memory.md",
        "Memory",
        "Cross-session knowledge persistence and search"
    ),
    guide!(
        "14-headless-mode.md",
        "Headless Mode and Scripting",
        "Non-interactive CLI for automation and CI/CD"
    ),
    guide!(
        "15-agent-mode.md",
        "Agent Mode and IDE Integration",
        "ACP stdio transport, WebSocket relay, SDK integration"
    ),
    guide!(
        "16-subagents.md",
        "Subagents and Personas",
        "Spawning parallel child agents with specialized roles"
    ),
    guide!(
        "17-sessions.md",
        "Session Management",
        "Save, load, resume, rewind, and compact sessions"
    ),
    guide!(
        "18-sandbox.md",
        "Sandbox Mode",
        "OS-level filesystem and network isolation"
    ),
    guide!(
        "19-plan-mode.md",
        "Plan Mode",
        "Structured planning with approval dialogs"
    ),
    guide!(
        "20-background-tasks.md",
        "Background Tasks and Monitoring",
        "Background commands, /loop, monitor, scheduler"
    ),
    guide!(
        "21-terminal-support.md",
        "Terminal Support and Troubleshooting",
        "tmux, Byobu, Zellij, SSH, truecolor, clipboard, and diagnostics"
    ),
    guide!(
        "22-permissions-and-safety.md",
        "Permissions and Safety",
        "Modes, authorization order, allow/ask/deny rules, matching, and hooks"
    ),
    guide!(
        "23-dashboard.md",
        "Agent Dashboard",
        "Live multi-session roster: peek, dispatch, pin, stop, and search"
    ),
    guide!(
        "24-monitoring-usage.md",
        "Monitoring Usage (External OpenTelemetry)",
        "Export usage metrics to a customer OpenTelemetry collector"
    ),
    guide!(
        "25-status-line.md",
        "Status Line",
        "A bottom row of live session context, or the output of your own script"
    ),
    guide!(
        "26-config-reference.md",
        "Configuration Reference",
        "Field list for config.toml, managed_config.toml, and requirements.toml"
    ),
    // Direct include_str! so gazelle can put this file in compile_data.
    // `guide!` hides the path inside concat!($file) and gazelle cannot see it.
    Doc {
        filename: "27-fuigo-clone.md",
        title: "fuigo clone",
        description: "Depth-1 Grove clone, --full-history, and safe deepen/switch commands",
        content: include_str!("../docs/user-guide/27-fuigo-clone.md"),
    },
    guide!(
        "28-named-sessions.md",
        "Named Sessions and Peer Messaging",
        "Sessions on one machine list each other and send messages; on by default, with /peers, holds and limits"
    ),
    guide!(
        "29-vscode-extension.md",
        "VS Code Extension",
        "The native extension for VS Code, Cursor and other forks: chat panel, edit diffs, permission prompts, settings"
    ),
    guide!(
        "30-remote-control.md",
        "Remote Control from a Phone",
        "Not available in this release; arrives in a later release"
    ),
    guide!(
        "31-computer-control.md",
        "Computer and Browser Control",
        "Enable screen tools, review permissions and stop a task"
    ),
    guide!(
        "32-screen-reader.md",
        "Screen reader (preview)",
        "Read conversation, tools and decisions in terminal history"
    ),
];

/// Non-user-guide reference docs.
/// Separate from USER_GUIDE: they live under `docs/` (not `docs/user-guide/`) and are not extracted to disk.
/// They also skip the NN-*.md managed naming pattern.
/// Bundled via `include_str!` so they are available at runtime without a docs path.
static REFERENCE_DOCS: &[Doc] = &[
    Doc {
        filename: "hooks-and-plugins.md",
        title: "Hooks & Plugins Guide",
        description: "Using hooks, plugins, and marketplace",
        content: include_str!("../docs/hooks-and-plugins.md"),
    },
    Doc {
        filename: "custom-hooks.md",
        title: "Creating Custom Hooks",
        description: "Writing your own hooks and matchers",
        content: include_str!("../docs/custom-hooks.md"),
    },
];

// ── Public API ───────────────────────────────────────────────────────────────

/// Find a doc by title (case-insensitive). Returns the static entry.
pub fn find_doc(title: &str) -> Option<&'static Doc> {
    USER_GUIDE
        .iter()
        .chain(REFERENCE_DOCS.iter())
        .find(|d| d.title.eq_ignore_ascii_case(title))
}

/// All doc titles, zero allocation.
pub fn all_titles() -> impl Iterator<Item = &'static str> {
    USER_GUIDE
        .iter()
        .chain(REFERENCE_DOCS.iter())
        .map(|d| d.title)
}

/// Returns the content of a how-to document by exact title match (case-insensitive).
pub fn get_howto_doc(title: &str) -> Option<&'static str> {
    find_doc(title).map(|d| d.content)
}

/// Returns a list of available how-to titles for the model to choose from.
pub fn list_howto_titles() -> Vec<String> {
    all_titles().map(String::from).collect()
}

/// Returns all docs as owned `DocEntry` values for the TUI doc picker.
pub fn default_howto_entries() -> Vec<DocEntry> {
    USER_GUIDE
        .iter()
        .chain(REFERENCE_DOCS.iter())
        .map(DocEntry::from)
        .collect()
}

/// Extract user-guide docs to `<fuigo_home>/docs/user-guide/`.
///
/// Called from the pager binary startup so the model can read them from disk.
pub fn extract_user_guide_docs(fuigo_home: &std::path::Path) {
    let docs_dir = fuigo_home.join("docs").join("user-guide");
    if let Err(e) = std::fs::create_dir_all(&docs_dir) {
        tracing::warn!(error = %e, "Failed to create user-guide docs directory");
        return;
    }
    for doc in USER_GUIDE {
        let path = docs_dir.join(doc.filename);
        // F7: every launch used to rewrite all of them; skip a file that already matches.
        if std::fs::read(&path).is_ok_and(|on_disk| on_disk == doc.content.as_bytes()) {
            continue;
        }
        if let Err(e) = std::fs::write(&path, doc.content) {
            tracing::debug!(error = %e, filename = doc.filename, "Failed to extract user-guide doc");
        }
    }
    // Clean up stale docs: only files an earlier launch listed in the manifest as its own and that USER_GUIDE no
    // longer has. A file the user put here is never in the manifest, so it is never removed.
    let manifest = docs_dir.join(MANIFEST);
    let current: Vec<&str> = USER_GUIDE.iter().map(|d| d.filename).collect();
    if let Ok(previous) = std::fs::read_to_string(&manifest) {
        for name in previous.lines() {
            let ours =
                name.ends_with(".md") && !name.contains(['/', '\\']) && !name.starts_with('.');
            if ours
                && !current.contains(&name)
                && let Err(e) = std::fs::remove_file(docs_dir.join(name))
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::debug!(error = %e, filename = name, "Failed to remove stale user-guide doc");
            }
        }
    }
    let listing = current.join("\n");
    if std::fs::read_to_string(&manifest).ok().as_deref() != Some(listing.as_str())
        && let Err(e) = std::fs::write(&manifest, listing)
    {
        tracing::debug!(error = %e, "Failed to write the user-guide manifest");
    }
}

/// The list of docs Fuigo wrote into the user-guide directory, read back on the next launch for cleanup.
const MANIFEST: &str = ".fuigo-managed";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_guide_entries_are_valid() {
        for doc in USER_GUIDE {
            assert!(!doc.content.is_empty(), "Doc {} is empty", doc.filename);
            assert!(
                !doc.title.is_empty(),
                "Doc {} has empty title",
                doc.filename
            );
            assert!(
                !doc.description.is_empty(),
                "Doc {} has empty description",
                doc.filename
            );
            assert!(
                doc.content.starts_with('#'),
                "Doc {} should start with a markdown header",
                doc.filename
            );
        }
    }

    /// The one line in the whole guide allowed to spell an upstream-vendor host: the xAI
    /// inference endpoint in the "ChatGPT and Grok subscriptions" config example. It is the
    /// provider's wire value -- `fuigo login --provider xai` is a documented route and the
    /// subscription credential is only attached to requests aimed at exactly this URL -- so
    /// it is the same class as the wire-value parsers the rest of the tree keeps in the
    /// provider's spelling. Nothing else qualifies.
    const GUIDE_WIRE_VALUE_ALLOWLIST: &[(&str, &str)] = &[(
        "02-authentication.md",
        r#"base_url = "https://api.x.ai/v1""#,
    )];

    /// Every line of `content` that names an upstream-vendor host, unless it is the allowlisted wire value.
    fn upstream_vendor_hits(filename: &str, content: &str) -> Vec<String> {
        content
            .lines()
            .filter(|line| {
                let lower = line.to_ascii_lowercase();
                lower.contains("x.ai") || lower.contains("grok.com")
            })
            .filter(|line| {
                !GUIDE_WIRE_VALUE_ALLOWLIST
                    .iter()
                    .any(|(file, exact)| *file == filename && line.trim() == *exact)
            })
            .map(|line| format!("{filename}: {line}"))
            .collect()
    }

    /// The guide is rendered in-TUI by `/docs`, extracted to `<fuigo_home>/docs/user-guide`, and
    /// read by the model, so every sentence in it is user-reachable. It must describe Fuigo --
    /// npm install, a FluxRouter key, FluxRouter docs -- not the upstream vendor's install
    /// script, login host, console or docs. Checked on the embedded copies (what ships) AND on
    /// every file in the source directory (what a future `guide!` row would embed), so a new
    /// guide cannot bring a vendor URL back with it.
    #[test]
    fn user_guide_never_sends_the_user_to_the_upstream_vendor() {
        let mut hits = Vec::new();
        for doc in USER_GUIDE.iter().chain(REFERENCE_DOCS.iter()) {
            hits.extend(upstream_vendor_hits(doc.filename, doc.content));
        }
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("docs")
            .join("user-guide");
        let mut on_disk = 0;
        for entry in std::fs::read_dir(&dir).expect("docs/user-guide is part of the crate") {
            let path = entry.expect("dir entry").path();
            if path.extension().is_some_and(|e| e == "md") {
                on_disk += 1;
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let content = std::fs::read_to_string(&path).expect("guide file");
                hits.extend(upstream_vendor_hits(&name, &content));
            }
        }
        assert!(
            on_disk >= USER_GUIDE.len(),
            "read {on_disk} guide files from {}, fewer than the {} embedded",
            dir.display(),
            USER_GUIDE.len()
        );
        assert!(
            hits.is_empty(),
            "user-guide lines that send the user to the upstream vendor:\n{}",
            hits.join("\n")
        );
        // The allowlist is an exact line, present exactly once in its file: a second copy, a
        // reworded copy or a copy in another guide is a new hit, not a wire value.
        for (file, exact) in GUIDE_WIRE_VALUE_ALLOWLIST {
            let doc = USER_GUIDE
                .iter()
                .find(|d| d.filename == *file)
                .expect("allowlisted file is embedded");
            let copies = doc.content.lines().filter(|l| l.trim() == *exact).count();
            assert_eq!(
                copies, 1,
                "{file}: {exact:?} must appear exactly once, found {copies}"
            );
        }
    }

    #[test]
    fn user_guide_entries_have_no_duplicates() {
        let mut seen = std::collections::HashSet::new();
        for doc in USER_GUIDE {
            assert!(
                seen.insert(doc.filename),
                "Duplicate doc in list: {}",
                doc.filename
            );
        }
    }

    #[test]
    fn default_howto_entries_includes_all_user_guide_docs() {
        let entries = default_howto_entries();
        assert_eq!(entries.len(), USER_GUIDE.len() + REFERENCE_DOCS.len());
        for (i, doc) in USER_GUIDE.iter().enumerate() {
            assert_eq!(entries[i].title, doc.title, "Entry {} title mismatch", i);
        }
    }

    #[test]
    fn find_doc_is_case_insensitive() {
        let doc = find_doc("getting started").expect("should find Getting Started");
        assert_eq!(doc.title, "Getting Started");
        assert!(find_doc("nonexistent guide").is_none());
    }

    #[test]
    fn all_titles_covers_both_tables() {
        let titles: Vec<_> = all_titles().collect();
        assert_eq!(titles.len(), USER_GUIDE.len() + REFERENCE_DOCS.len());
    }

    #[test]
    fn get_howto_doc_delegates_to_find_doc() {
        assert!(get_howto_doc("Getting Started").is_some());
        assert!(get_howto_doc("Hooks & Plugins Guide").is_some());
        assert!(get_howto_doc("no such doc").is_none());
    }

    #[test]
    fn list_howto_titles_returns_all() {
        let titles = list_howto_titles();
        assert_eq!(titles.len(), USER_GUIDE.len() + REFERENCE_DOCS.len());
    }

    #[test]
    fn extract_writes_docs_and_cleans_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let docs_dir = tmp.path().join("docs").join("user-guide");

        std::fs::create_dir_all(&docs_dir).unwrap();
        // An earlier launch wrote 99-removed.md and listed it; the user added the others.
        std::fs::write(docs_dir.join(MANIFEST), "01-kept.md\n99-removed.md").unwrap();
        std::fs::write(docs_dir.join("99-removed.md"), "stale").unwrap();
        std::fs::write(docs_dir.join("notes.md"), "user notes").unwrap();
        std::fs::write(docs_dir.join("98-my-notes.md"), "user notes").unwrap();

        extract_user_guide_docs(tmp.path());

        for doc in USER_GUIDE {
            let path = docs_dir.join(doc.filename);
            assert!(path.exists(), "Expected doc {} to exist", doc.filename);
            let got = std::fs::read_to_string(&path).unwrap();
            assert_eq!(got, doc.content, "Content mismatch for {}", doc.filename);
        }
        assert!(
            !docs_dir.join("99-removed.md").exists(),
            "Stale doc should be cleaned up"
        );
        assert!(
            docs_dir.join("notes.md").exists(),
            "User file should not be deleted"
        );
        assert!(
            docs_dir.join("98-my-notes.md").exists(),
            "A user file named like a doc should not be deleted"
        );
        let listed = std::fs::read_to_string(docs_dir.join(MANIFEST)).unwrap();
        assert_eq!(listed.lines().count(), USER_GUIDE.len());
    }

    /// F7: a second launch rewrites no doc whose content already matches, and repairs one that differs.
    #[cfg(unix)]
    #[test]
    fn extract_user_guide_docs_skips_unchanged_files() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir().unwrap();
        extract_user_guide_docs(tmp.path());
        let docs_dir = tmp.path().join("docs").join("user-guide");
        let first = USER_GUIDE[0].filename;
        let second = USER_GUIDE[1].filename;
        std::fs::write(docs_dir.join(first), "edited").unwrap();
        let mtime = |name: &str| {
            let meta = std::fs::metadata(docs_dir.join(name)).unwrap();
            (meta.mtime(), meta.mtime_nsec())
        };
        let before = mtime(second);
        std::thread::sleep(std::time::Duration::from_millis(20));
        extract_user_guide_docs(tmp.path());
        assert_eq!(mtime(second), before, "an unchanged doc was rewritten");
        assert_eq!(
            std::fs::read_to_string(docs_dir.join(first)).unwrap(),
            USER_GUIDE[0].content
        );
    }

    /// P10. The memory guide shipped four wrong defaults, telling users that Dream
    /// consolidation and the pre-compaction flush run automatically when both are off.
    /// This guide is compiled into the binary, so a wrong line here is a shipped
    /// product claim, not a documentation nit.
    ///
    /// The matching pin on the code side is
    /// `fuigo_config_types::memory::tests::documented_memory_defaults_match_the_code`.
    /// A default that changes must change here too, and vice versa.
    #[test]
    fn memory_guide_publishes_the_real_defaults() {
        let guide = USER_GUIDE
            .iter()
            .find(|d| d.filename == "13-memory.md")
            .expect("13-memory.md is in the user guide");
        let c = guide.content;

        for row in [
            "| `enabled` | `false` | Enable automatic Dream consolidation |",
            "| `enabled` | `false` | Enable the pre-compaction memory flush |",
        ] {
            assert!(
                c.contains(row),
                "13-memory.md lost the corrected row: {row}"
            );
        }
        assert!(
            c.contains("| `idle_timeout_secs` | unset |"),
            "13-memory.md must not claim a 300s idle-flush default"
        );
        assert!(
            c.contains("Dream is **off by default**"),
            "13-memory.md must not claim Dream runs automatically"
        );
        // The one that is genuinely on, and was documented as off.
        assert!(
            c.contains("| `enabled` | `true` | Enable memory."),
            "13-memory.md must document memory as enabled by default"
        );

        // Claims the old text made that must not come back.
        for stale in [
            "Dream also runs automatically",
            "# Run automatic consolidation (default: true)",
            "| `enabled` | `true` | Enable automatic Dream consolidation |",
            "| `enabled` | `true` | Enable the pre-compaction memory flush |",
            "| `idle_timeout_secs` | `300` |",
            "| `enabled` | `false` | Enable memory |",
        ] {
            assert!(
                !c.contains(stale),
                "13-memory.md reintroduced a false default: {stale}"
            );
        }
    }
}
