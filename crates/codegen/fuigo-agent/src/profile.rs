//! Profile permissions before session config, dependency pruning and provider availability.
use crate::config::{AGENT_TASK_CLASSIFIER_RE, AgentDefinition, short_tool_name, tool_id_matches};
use fuigo_sampling_types::HostedTool;
use fuigo_tools::bridge::ToolBridge;
use fuigo_tools::registry::types::ToolConfig;
use fuigo_tools::types::tool::ToolKind;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileGrant {
    pub file: bool,
    pub declared_ids: Vec<String>,
    pub inject_default_tools: bool,
    pub excluded_ids: Vec<String>,
    pub hosted_ids: Vec<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub child_types: Option<Vec<String>>,
}

impl ProfileGrant {
    pub fn allows(&self, id: &str) -> bool {
        (self.inject_default_tools || tool_id_matches(&self.declared_ids, id))
            && !tool_id_matches(&self.excluded_ids, id)
    }

    pub fn inline_definition(&self, name: &str) -> AgentDefinition {
        let mut def = AgentDefinition::builtin_defaults(name, "Saved session profile");
        let kinds = ToolBridge::get_builder().known_tool_kinds();
        def.tool_config.tools = self
            .declared_ids
            .iter()
            .map(|id| {
                def.tool_config
                    .tools
                    .iter()
                    .find(|t| &t.id == id)
                    .cloned()
                    .unwrap_or_else(|| {
                        let mut tool = ToolConfig::from_id(id);
                        tool.kind = kinds.get(id).copied();
                        tool
                    })
            })
            .collect();
        def.inject_default_tools = self.inject_default_tools;
        def
    }

    pub fn constrain(&self, def: &mut AgentDefinition) {
        def.inject_default_tools &= self.inject_default_tools;
        def.tool_config
            .tools
            .retain(|tc| tool_id_matches(&self.declared_ids, &tc.id));
        def.profile_grant = Some(std::sync::Arc::new(self.clone()));
    }
}

impl AgentDefinition {
    pub fn permits_hosted(&self, id: &str) -> bool {
        self.hosted_tool_allowed(id)
            && self
                .profile_grant
                .as_ref()
                .is_none_or(|g| g.hosted_ids.iter().any(|s| s == id))
    }

    pub fn permits_memory(&self, name: &str) -> bool {
        let id = format!("FuigoBuild:{name}");
        (self.inject_default_tools || self.tool_config.tools.iter().any(|t| t.id == id))
            && self.selector_allows(&id, None)
            && self.profile_grant.as_ref().is_none_or(|g| g.allows(&id))
            && !tool_id_matches(&self.disallowed_tools, &id)
            && self.session_tools_allowed(&id)
    }

    pub fn profile_grant(&self) -> Option<ProfileGrant> {
        if self.builtin_name.is_some() && !self.has_empty_curated_toolset() {
            return None;
        }
        let declared_ids: Vec<_> = self
            .tool_config
            .tools
            .iter()
            .map(|t| t.id.clone())
            .collect();
        // A future default injection was never excluded by this profile.
        let mut excluded_ids: Vec<_> = ToolBridge::get_builder()
            .known_tool_kinds()
            .into_iter()
            .filter(|(id, kind)| {
                let declared = self.tool_config.tools.iter().find(|tc| tc.id == *id);
                let kind = declared.map_or(Some(*kind), |tc| tc.kind);
                (declared.is_some() || self.inject_default_tools)
                    && (!self.selector_allows(id, kind)
                        || tool_id_matches(&self.disallowed_tools, id)
                        || !self.session_tools_allowed(id))
            })
            .map(|(id, _)| id)
            .collect();
        excluded_ids.sort_unstable();
        let hosted_ids = [
            "web_search",
            "x_search",
            HostedTool::ProgrammaticToolCalling.wire_name(),
        ]
        .into_iter()
        .filter(|id| self.hosted_tool_allowed(id))
        .map(String::from)
        .collect();
        Some(ProfileGrant {
            file: self.source_path.is_some(),
            declared_ids,
            inject_default_tools: self.inject_default_tools,
            excluded_ids,
            hosted_ids,
            child_types: crate::builder::profile_child_types(self),
        })
    }

    pub(crate) fn selector_allows(&self, id: &str, kind: Option<ToolKind>) -> bool {
        self.tools.is_empty()
            || tool_id_matches(&self.tools, id)
            || matches!(kind, Some(ToolKind::SearchTool | ToolKind::UseTool))
            || self.tools.iter().any(|entry| {
                kind.is_some() && fuigo_tools::types::kind_for(entry) == kind
                    || AGENT_TASK_CLASSIFIER_RE.is_match(entry)
                        && ["task", "get_task_output", "kill_task", "wait_tasks"]
                            .contains(&short_tool_name(id))
            })
    }
}
