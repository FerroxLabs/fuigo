use super::persistence::{PersistenceHandle, Summary};
use super::storage::summary_write::{SummaryPatch, apply_patch_locked};
use fuigo_agent::{AgentDefinition, profile::ProfileGrant};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPolicy {
    #[default]
    #[serde(skip)]
    Legacy,
    // Only the creator sees Fresh. Even a crash immediately after init leaves Pending on disk.
    #[serde(skip_deserializing, rename = "pending")]
    Fresh,
    Pending,
    Stock {
        denied: Vec<String>,
    },
    Restricted {
        denied: Vec<String>,
        grant: Arc<ProfileGrant>,
    },
}

impl ToolPolicy {
    pub fn legacy(&self) -> bool {
        matches!(self, Self::Legacy)
    }

    pub fn read<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).unwrap_or(Self::Pending))
    }

    pub fn grant(&self) -> Option<&ProfileGrant> {
        match self {
            Self::Restricted { grant, .. } => Some(grant),
            _ => None,
        }
    }

    pub fn interrupted() -> AgentDefinition {
        fuigo_config::mcp_bearer_file::record_note(
            "Session creation was interrupted or its tool policy is unreadable. Resuming without tools.".to_owned(),
        );
        Self::empty("unavailable-profile")
    }

    pub fn empty(name: &str) -> AgentDefinition {
        let mut def = AgentDefinition::builtin_defaults(name, "Session without tools");
        def.inject_default_tools = false;
        def.tool_config = Default::default();
        def
    }
}

impl PersistenceHandle {
    pub(super) fn restore_tools(&mut self, summary: &Summary) {
        self.tool_policy = summary.session_tool_policy.clone();
        self.saved_agent = summary.agent_name.clone();
    }

    pub(crate) async fn bind_tools(
        &self,
        def: &mut AgentDefinition,
        writer: &fuigo_session_writer::SessionWriter,
    ) -> std::io::Result<()> {
        match &self.tool_policy {
            ToolPolicy::Fresh if !self.is_noop() => {
                let denied = def.creation_denied.clone();
                let policy = match &def.profile_grant {
                    Some(grant) => ToolPolicy::Restricted {
                        denied,
                        grant: grant.clone(),
                    },
                    None => ToolPolicy::Stock { denied },
                };
                let patch = SummaryPatch {
                    initial_tools: Some((def.name.clone(), policy)),
                    ..Default::default()
                };
                let writer = writer.clone();
                tokio::task::spawn_blocking(move || apply_patch_locked(&writer, &patch))
                    .await
                    .map_err(std::io::Error::other)??;
            }
            ToolPolicy::Restricted { denied, .. } | ToolPolicy::Stock { denied } => {
                def.disallowed_tools.extend_from_slice(denied);
                def.creation_denied.clone_from(denied);
            }
            _ => {}
        }
        Ok(())
    }
}
