//! Opt-in presentation only. Never remove tools, alter schemas or modify registry.
use fuigo_sampling_types::ToolSpec;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Deserialize)]
struct Entry {
    name: String,
    original: String,
    parameters: serde_json::Value,
    compact: String,
}

fn catalog() -> &'static [Entry] {
    static CATALOG: OnceLock<Vec<Entry>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("compact_tool_descriptions.json"))
            .expect("checked built-in description catalog")
    })
}

pub(crate) fn native_search_arguments(arguments: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .is_some_and(|v| v.get("scope").and_then(|v| v.as_str()) == Some("native"))
}

pub(crate) fn fingerprint(tool: &ToolSpec) -> String {
    blake3::hash(&serde_json::to_vec(tool).expect("serializable tool spec"))
        .to_hex()
        .to_string()
}

/// Session-owned presentation hints, not permission state. Reconciled with the
/// currently eligible projection for EVERY request. No cross-session globals.
#[derive(Debug, Clone, Default)]
pub(crate) struct NativePresentation {
    task: String,
    catalog: Vec<ToolSpec>,
    selected: std::collections::BTreeMap<String, String>,
    full: bool,
    enabled: bool,
    restored: bool,
    mode: Option<String>,
    checkpoint: Option<PresentationHints>,
}

/// Bounded, untrusted presentation hints. Never persisted authority.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresentationHints {
    mode: String,
    selected: std::collections::BTreeMap<String, String>,
}

const HINTS_FILE: &str = "tool-presentation.json";

/// Persist `hints` in the session folder, as its writer (F5-C6).
pub(crate) async fn persist_hints_as(
    writer: &fuigo_session_writer::SessionWriter,
    hints: &PresentationHints,
) -> std::io::Result<()> {
    crate::session::storage::write_bytes_atomic_as_async(
        writer,
        &writer.dir().join(HINTS_FILE),
        serde_json::to_vec(hints).map_err(std::io::Error::other)?,
    )
    .await
}

/// Tests: [`persist_hints_as`] with a writer claimed for `dir`.
#[cfg(test)]
pub(crate) async fn persist_hints(
    dir: &std::path::Path,
    hints: &PresentationHints,
) -> std::io::Result<()> {
    let writer =
        fuigo_session_writer::SessionWriter::try_claim(uuid::Uuid::now_v7().to_string(), dir)
            .map_err(|_busy| std::io::Error::other("busy"))?;
    persist_hints_as(&writer, hints).await
}

/// The advertised list for an enabled projection: deferred schemas stay hidden unless selected (or `full`),
/// and `search_tool` names what is still hidden. Tool order and every visible schema are preserved.
fn render(
    tools: Vec<ToolSpec>,
    deferred: &std::collections::BTreeSet<String>,
    full: bool,
    selected: impl Fn(&ToolSpec) -> bool,
) -> Vec<ToolSpec> {
    let hidden: Vec<_> = tools
        .iter()
        .filter(|t| deferred.contains(&t.name) && !selected(t))
        .map(|t| t.name.clone())
        .collect();
    let mut visible: Vec<_> = tools
        .into_iter()
        .filter(|t| full || !deferred.contains(&t.name) || selected(t))
        .collect();
    if let Some(search) = visible.iter_mut().find(|t| t.name == "search_tool") {
        let base = search.description.get_or_insert_with(String::new);
        if !hidden.is_empty() && !full {
            base.push_str(" Native media tools are available via scope=native: ");
            // Names come only from eligible native registry, never descriptions
            // from external servers. Keep the discovery hint bounded.
            base.push_str(
                &hidden
                    .iter()
                    .take(16)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            base.push_str(". Search reveals schemas for the next request; call native tools directly, never through use_tool. Discovery is not approval.");
        }
    }
    visible
}

impl NativePresentation {
    pub(crate) fn load(dir: &std::path::Path) -> Self {
        use std::io::Read;
        let result = (|| -> std::io::Result<PresentationHints> {
            let file = std::fs::File::open(dir.join(HINTS_FILE))?;
            let mut bytes = Vec::new();
            file.take(8193).read_to_end(&mut bytes)?;
            if bytes.len() > 8192 {
                return Err(std::io::Error::other("presentation hints oversized"));
            }
            let hints: PresentationHints =
                serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
            if !matches!(hints.mode.as_str(), "full" | "compact" | "adaptive")
                || hints.selected.len() > 8
                || hints.selected.iter().any(|(name, hash)| {
                    name.len() > 256
                        || hash.len() != 64
                        || !hash.bytes().all(|c| c.is_ascii_hexdigit())
                })
            {
                return Err(std::io::Error::other("invalid presentation hints"));
            }
            Ok(hints)
        })();
        match result {
            Ok(hints) => Self {
                selected: hints.selected.clone(),
                mode: Some(hints.mode.clone()),
                restored: true,
                checkpoint: Some(hints),
                ..Default::default()
            },
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(%error, "Ignoring invalid presentation hints; using configured default");
                }
                Self::default()
            }
        }
    }

    pub(crate) fn mode(&self) -> String {
        // Explicit host configuration, including full/unknown, overrides saved hints.
        std::env::var("FUIGO_TOOL_PRESENTATION")
            .ok()
            .or_else(|| self.mode.clone())
            .unwrap_or_else(|| "full".into())
    }

    pub(crate) fn pending_checkpoint(&self) -> Option<PresentationHints> {
        let mode = self.mode();
        if self.checkpoint.is_none() && !matches!(mode.as_str(), "compact" | "adaptive") {
            return None;
        }
        let hints = PresentationHints {
            mode: if matches!(mode.as_str(), "compact" | "adaptive") {
                mode
            } else {
                "full".into()
            },
            selected: self
                .selected
                .iter()
                .take(8)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        };
        (self.checkpoint.as_ref() != Some(&hints)).then_some(hints)
    }

    pub(crate) fn checkpoint_saved(&mut self, hints: PresentationHints) {
        self.checkpoint = Some(hints);
    }

    pub(crate) fn project(
        &mut self,
        task: &str,
        tools: Vec<ToolSpec>,
        deferred: &std::collections::BTreeSet<String>,
        enabled: bool,
    ) -> Vec<ToolSpec> {
        if self.task != task {
            self.task = task.to_owned();
            if !self.restored {
                self.selected.clear();
            }
            self.restored = false;
            self.full = false;
        }
        self.enabled = enabled;
        self.catalog = tools
            .iter()
            .filter(|t| deferred.contains(&t.name))
            .cloned()
            .collect();
        self.selected.retain(|name, hash| {
            self.catalog
                .iter()
                .any(|t| &t.name == name && fingerprint(t) == *hash)
        });
        if !enabled {
            return tools;
        }
        let selected = &self.selected;
        render(tools, deferred, self.full, |t| {
            selected.contains_key(&t.name)
        })
    }

    /// What [`Self::project`] would advertise from the current selection, without touching any state.
    /// Cache-aligned side calls use it only before this session actor has sent a main-turn request.
    pub(crate) fn preview(
        &self,
        tools: Vec<ToolSpec>,
        deferred: &std::collections::BTreeSet<String>,
        enabled: bool,
    ) -> Vec<ToolSpec> {
        if !enabled {
            return tools;
        }
        render(tools, deferred, self.full, |t| {
            self.selected
                .get(&t.name)
                .is_some_and(|hash| *hash == fingerprint(t))
        })
    }

    pub(crate) fn discover(&mut self, query: &str, limit: usize) -> serde_json::Value {
        if !self.enabled {
            return serde_json::json!({"results": [], "available": false, "note": "Native activation unavailable in current execution state"});
        }
        if query.len() > 256 || query.trim().is_empty() || limit == 0 {
            return serde_json::json!({"results": [], "note": "Use a nonempty query of at most256 bytes and positive limit"});
        }
        let query = query.to_lowercase();
        let words: Vec<_> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .collect();
        let mut candidates: Vec<_> = self
            .catalog
            .iter()
            .filter_map(|tool| {
                let text = format!(
                    "{} {}",
                    tool.name,
                    tool.description.as_deref().unwrap_or("")
                )
                .to_lowercase();
                let score = if tool.name.eq_ignore_ascii_case(query.trim()) {
                    usize::MAX
                } else {
                    words.iter().filter(|word| text.contains(**word)).count()
                };
                (score > 0).then_some((score, tool))
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        let mut results = Vec::new();
        for (_, tool) in candidates.into_iter().take(limit.min(3)) {
            let row = serde_json::json!({"tool_name":tool.name,"description":tool.description,"input_schema":tool.parameters});
            let mut proposed = results.clone();
            proposed.push(row.clone());
            if serde_json::to_vec(&proposed).unwrap().len() > 15000 {
                // Preserve full schema validity; next request exposes everything
                // rather than truncating the selected tool's argument contract.
                self.full = true;
                return serde_json::json!({"results":results,"note":"Schema result limit reached; full eligible tools will be advertised next request. No tools were executed."});
            }
            self.selected.insert(tool.name.clone(), fingerprint(tool));
            results.push(row);
        }
        if self.selected.len() >= 8 {
            self.full = true;
        }
        serde_json::json!({"results":results,"available":true,
            "note":"Selected native schemas will be advertised next request. Call original tool names directly; all ordinary approvals and limits still apply. No tool executed."})
    }
}

pub(crate) fn present(tools: &mut [ToolSpec], compact: bool) {
    if !compact {
        return;
    }
    for tool in tools {
        // Match the complete known schema and description, not merely a name.
        // Custom definitions and future schema revisions retain their full docs.
        if let Some(entry) = catalog().iter().find(|entry| {
            entry.name == tool.name
                && tool.description.as_deref() == Some(entry.original.as_str())
                && entry.parameters == tool.parameters
        }) {
            tool.description = Some(entry.compact.clone());
        }
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn presentation_restart_reconciles_hints_and_child_restrictions() {
        let dir = tempfile::tempdir().unwrap();
        let tools = native_tools();
        let hints = PresentationHints {
            mode: "adaptive".into(),
            selected: std::collections::BTreeMap::from([(
                "image_gen".into(),
                fingerprint(&tools[2]),
            )]),
        };
        persist_hints(dir.path(), &hints).await.unwrap();
        let deferred = std::collections::BTreeSet::from(["image_gen".into()]);
        let mut restored = NativePresentation::load(dir.path());
        assert_eq!(restored.mode.as_deref(), Some("adaptive"));
        assert_eq!(
            restored
                .project("resumed", tools.clone(), &deferred, true)
                .len(),
            3
        );
        // Compactions/model requests do not reset the running task's hints.
        for _ in 0..2 {
            assert_eq!(
                restored
                    .project("resumed", tools.clone(), &deferred, true)
                    .len(),
                3
            );
        }
        let mut child = NativePresentation::load(dir.path());
        assert_eq!(
            child
                .project("child", tools[..2].to_vec(), &deferred, true)
                .len(),
            2
        );
        assert!(
            child.selected.is_empty(),
            "restored hints cannot add child-ineligible tools"
        );
        assert_eq!(
            restored.selected.len(),
            1,
            "child reconciliation is private"
        );
        let mut changed = tools.clone();
        changed[2].parameters["required"] = serde_json::json!(["different"]);
        let mut restarted = NativePresentation::load(dir.path());
        assert_eq!(
            restarted.project("resumed", changed, &deferred, true).len(),
            2
        );
        assert!(restarted.selected.is_empty());
    }

    #[tokio::test]
    async fn invalid_presentation_hints_never_restore_selection() {
        let dir = tempfile::tempdir().unwrap();
        let hints = PresentationHints {
            mode: "adaptive".into(),
            selected: std::collections::BTreeMap::from([(
                "image_gen".into(),
                "not-a-fingerprint".into(),
            )]),
        };
        persist_hints(dir.path(), &hints).await.unwrap();
        assert!(NativePresentation::load(dir.path()).selected.is_empty());
        std::fs::write(dir.path().join(HINTS_FILE), vec![b'x'; 8193]).unwrap();
        assert!(NativePresentation::load(dir.path()).selected.is_empty());
    }

    fn native_tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "search_tool".into(),
                description: Some("Search MCP".into()),
                parameters: serde_json::json!({}),
                freeform: None,
            },
            ToolSpec {
                name: "read_file".into(),
                description: Some("Read".into()),
                parameters: serde_json::json!({}),
                freeform: None,
            },
            ToolSpec {
                name: "image_gen".into(),
                description: Some("Generate image artwork".into()),
                parameters: serde_json::json!({"type":"object","required":["prompt"]}),
                freeform: None,
            },
        ]
    }

    #[test]
    fn native_discovery_activates_without_execution_and_preserves_schema() {
        let mut state = NativePresentation::default();
        let all = native_tools();
        let deferred = std::collections::BTreeSet::from(["image_gen".into()]);
        let visible = state.project("task", all.clone(), &deferred, true);
        assert_eq!(visible.len(), 2);
        assert!(
            visible[0]
                .description
                .as_ref()
                .unwrap()
                .contains("image_gen")
        );
        let found = state.discover("image_gen", 3);
        assert_eq!(found["results"][0]["input_schema"], all[2].parameters);
        let next = state.project("task", all.clone(), &deferred, true);
        assert_eq!(next.len(), 3);
        assert_eq!(next[2].parameters, all[2].parameters);
        assert_eq!(
            state.project("different-task", all, &deferred, true).len(),
            2
        );
    }

    #[test]
    fn preview_matches_project_without_mutating_state() {
        let json = |tools: &Vec<ToolSpec>| serde_json::to_string(tools).unwrap();
        let deferred = std::collections::BTreeSet::from(["image_gen".into()]);
        let mut state = NativePresentation::default();
        let hidden = state.preview(native_tools(), &deferred, true);
        assert_eq!(hidden.len(), 2);
        assert_eq!(
            json(&hidden),
            json(
                &state
                    .clone()
                    .project("task", native_tools(), &deferred, true)
            )
        );
        state.project("task", native_tools(), &deferred, true);
        state.discover("image_gen", 3);
        let before = format!("{state:?}");
        let revealed = state.preview(native_tools(), &deferred, true);
        assert_eq!(
            format!("{state:?}"),
            before,
            "preview must not mutate presentation state"
        );
        assert_eq!(revealed.len(), 3);
        assert_eq!(
            json(&revealed),
            json(
                &state
                    .clone()
                    .project("task", native_tools(), &deferred, true)
            )
        );
        let mut changed = native_tools();
        changed[2].parameters["required"] = serde_json::json!(["different"]);
        let stale = state.preview(changed.clone(), &deferred, true);
        assert_eq!(
            stale.len(),
            2,
            "a stale selection never reveals a changed schema"
        );
        assert_eq!(
            json(&stale),
            json(&state.clone().project("task", changed, &deferred, true))
        );
        assert_eq!(
            json(&state.preview(native_tools(), &deferred, false)),
            json(&native_tools())
        );
    }

    #[test]
    fn native_discovery_revocation_finalization_and_session_isolation() {
        let mut state = NativePresentation::default();
        let deferred = std::collections::BTreeSet::from(["image_gen".into()]);
        state.project("task", native_tools(), &deferred, true);
        state.discover("image", 3);
        let mut changed = native_tools();
        changed[2].parameters["required"] = serde_json::json!(["prompt", "approval"]);
        assert_eq!(
            state.project("task", changed, &deferred, true).len(),
            2,
            "schema revision invalidates activation"
        );
        state.project("task", native_tools()[..2].to_vec(), &deferred, true);
        assert_eq!(state.discover("image", 3)["results"], serde_json::json!([]));
        state.project("task", native_tools(), &deferred, false);
        assert_eq!(state.discover("image", 3)["available"], false);
        assert!(NativePresentation::default().selected.is_empty());
    }

    #[test]
    fn native_discovery_bounds_do_not_truncate_schema() {
        let mut state = NativePresentation::default();
        let mut tools = native_tools();
        tools[2].parameters["description"] = serde_json::json!("x".repeat(17000));
        let deferred = std::collections::BTreeSet::from(["image_gen".into()]);
        state.project("task", tools.clone(), &deferred, true);
        let result = state.discover("image", 3);
        assert!(result.to_string().len() < 16000);
        assert!(state.full);
        assert_eq!(
            state.project("task", tools.clone(), &deferred, true)[2].parameters,
            tools[2].parameters
        );
    }

    use crate::agent::config::Config;
    use fuigo_agent::{AgentBuilder, AgentDefinition, prompt::context::PromptAudience};

    async fn request_tools(
        mut definition: AgentDefinition,
        config: Option<&Config>,
        audience: PromptAudience,
        workflows: bool,
    ) -> Vec<ToolSpec> {
        use fuigo_tools::implementations::fuigo_build::{
            image_gen::ImageGenConfig, video_gen::VideoGenConfig,
        };
        if let Some(cfg) = config {
            assert!(cfg.apply_disabled_tools(&mut definition).is_empty());
        }
        let cwd = tempfile::tempdir().unwrap();
        let agent = AgentBuilder::new(
            cwd.path().to_owned(),
            std::sync::Arc::new(fuigo_tools::computer::local::LocalTerminalBackend::new()),
            fuigo_tools::notification::ToolNotificationHandle::noop(),
        )
        .from_definition(definition)
        .with_prompt_audience(audience)
        .with_bash_params(
            crate::tools::config::BashToolConfig::default().to_bash_params_json(None, None),
        )
        .with_subagents_enabled(true)
        .with_background_workflows_enabled(workflows)
        .with_image_gen_config(ImageGenConfig::Enabled {
            api_key: "test".into(),
            base_url: "http://127.0.0.1:1".into(),
            extra_headers: Default::default(),
            image_gen_enabled: true,
            image_edit_enabled: true,
            model_override: None,
            edit_model_override: None,
            tier_restricted: false,
        })
        .with_video_gen_config(VideoGenConfig::Enabled {
            api_key: "test".into(),
            base_url: "http://127.0.0.1:1".into(),
            extra_headers: Default::default(),
            zdr_video_output_s3: None,
            tier_restricted: false,
            zdr_restricted: false,
        })
        .build()
        .await
        .unwrap();
        agent
            .tool_definitions_builtins_only()
            .await
            .into_iter()
            .map(ToolSpec::from)
            .collect()
    }

    // Linux primary request captured with request_tools at c42cfeadc, before TOOLSW2.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stock_request_preserves_every_tool_byte() {
        let mut current = request_tools(
            AgentDefinition::fuigo_build_plan(),
            Some(&Config::default()),
            PromptAudience::Primary,
            false,
        )
        .await;
        assert_eq!(NativePresentation::default().mode(), "full");
        present(&mut current, false);
        assert_eq!(
            include_str!("stock_request_linux.json"),
            serde_json::to_string(&current).unwrap()
        );
    }

    #[tokio::test]
    async fn scheduler_create_catalog_matches_live_schema_and_description() {
        let current = request_tools(
            AgentDefinition::fuigo_build_plan(),
            Some(&Config::default()),
            PromptAudience::Primary,
            false,
        )
        .await;
        let tool = current
            .iter()
            .find(|tool| tool.name == "scheduler_create")
            .unwrap();
        let full = serde_json::to_value(tool).unwrap();
        let catalog: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("compact_tool_descriptions.json")).unwrap();
        let entry = catalog
            .iter()
            .find(|entry| entry["name"] == "scheduler_create")
            .unwrap();
        assert_eq!(full["description"], entry["original"]);
        assert_eq!(full["parameters"], entry["parameters"]);
        assert!(entry["compact"].as_str().unwrap().contains("30 days"));
        assert!(full["parameters"]["properties"].get("cron").is_some());
        assert!(full["parameters"]["properties"].get("on_files").is_some());
    }

    #[tokio::test]
    async fn config_opt_out_removes_only_selected_tools_for_both_audiences() {
        for audience in [PromptAudience::Primary, PromptAudience::Subagent] {
            let stock =
                request_tools(AgentDefinition::fuigo_build_plan(), None, audience, false).await;
            for (setting, name) in [
                ("[features]\nimage_edit = false", "image_edit"),
                ("[goal]\nenabled = false", "update_goal"),
            ] {
                assert!(stock.iter().any(|t| t.name == name), "{name} {audience:?}");
                let cfg = Config::new_from_toml_cfg(&toml::from_str(setting).unwrap()).unwrap();
                let actual = request_tools(
                    AgentDefinition::fuigo_build_plan(),
                    Some(&cfg),
                    audience,
                    false,
                )
                .await;
                assert_eq!(
                    actual.iter().map(|t| &t.name).collect::<Vec<_>>(),
                    stock
                        .iter()
                        .filter(|t| t.name != name)
                        .map(|t| &t.name)
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn compact_catalog_matches_live_builtins() {
        let mut tools = Vec::new();
        for definition in [
            AgentDefinition::codex(),
            AgentDefinition::fuigo_build_plan(),
        ] {
            tools.extend(request_tools(definition, None, PromptAudience::Primary, true).await);
        }
        let originals = tools.clone();
        present(&mut tools, true);
        let stale: Vec<_> = catalog()
            .iter()
            .filter(|entry| {
                !originals.iter().zip(&tools).any(|(before, after)| {
                    before.name == entry.name
                        && before.description.as_deref() == Some(&entry.original)
                        && before.parameters == entry.parameters
                        && after.description.as_deref() == Some(&entry.compact)
                })
            })
            .map(|entry| entry.name.as_str())
            .collect();
        let changed: Vec<_> = originals
            .iter()
            .filter(|t| stale.contains(&t.name.as_str()))
            .collect();
        assert!(
            stale.is_empty(),
            "Stale compact entries {stale:?}. Live definitions {}",
            serde_json::to_string(&changed).unwrap()
        );
    }

    fn fixture(entry: &Entry) -> ToolSpec {
        ToolSpec {
            name: entry.name.clone(),
            description: Some(entry.original.clone()),
            parameters: entry.parameters.clone(),
            freeform: None,
        }
    }

    #[test]
    fn compact_presentation_preserves_every_structural_schema() {
        let mut tools: Vec<_> = catalog().iter().map(fixture).collect();
        let before = tools.clone();
        present(&mut tools, true);
        assert_eq!(tools.len(), before.len());
        for (after, old) in tools.iter().zip(&before) {
            assert_eq!(after.name, old.name);
            assert_eq!(after.parameters, old.parameters);
            assert!(
                after.description.as_ref().unwrap().len() < old.description.as_ref().unwrap().len()
            );
        }
        let first = serde_json::to_value(&tools).unwrap();
        present(&mut tools, true);
        assert_eq!(
            serde_json::to_value(tools).unwrap(),
            first,
            "idempotent mirrored presentation"
        );
    }

    #[test]
    fn full_mode_and_custom_or_changed_definitions_are_untouched() {
        let entry = &catalog()[0];
        let mut full = vec![fixture(entry)];
        let before = serde_json::to_value(&full).unwrap();
        present(&mut full, false);
        assert_eq!(serde_json::to_value(full).unwrap(), before);
        let mut changed = vec![fixture(entry), fixture(entry), fixture(entry)];
        changed[0].description = Some("custom policy: require extra approval".into());
        changed[1].parameters["additionalProperties"] = serde_json::json!(false);
        changed[2].name = "external__run_terminal_command".into();
        let before = serde_json::to_value(&changed).unwrap();
        present(&mut changed, true);
        assert_eq!(serde_json::to_value(changed).unwrap(), before);
    }

    #[test]
    fn compact_catalog_preserves_critical_usage_constraints() {
        let get = |name| {
            catalog()
                .iter()
                .find(|entry| entry.name == name)
                .unwrap()
                .compact
                .as_str()
        };
        for text in [
            "block_until_ms=0",
            "120000",
            "300000",
            "kill_command_or_subagent",
            "40000",
            "full-log",
            "Do not poll",
        ] {
            assert!(get("run_terminal_command").contains(text), "{text}");
        }
        assert!(get("monitor").contains("kill_command_or_subagent"));
        for tool in ["image_to_video", "reference_to_video"] {
            assert!(get(tool).contains("when the user wants"));
        }
        for text in ["exact", "indentation", "uniquely", "replace_all"] {
            assert!(get("search_replace").contains(text), "{text}");
        }
        for text in [
            "immutable source/args",
            "restart is terminal",
            "higher",
            "not all branches",
        ] {
            assert!(get("workflow").contains(text), "{text}");
        }
    }
}
