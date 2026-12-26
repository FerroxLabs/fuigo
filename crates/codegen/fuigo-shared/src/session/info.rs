use agent_client_protocol as acp;

/// Identifies a session by its `id` and `cwd`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Info {
    pub id: acp::SessionId,
    /// The session folder's key text ([`fuigo_paths::path_key`]): its plain spelling for a UTF-8 folder. Keys the
    /// history bucket and is shown to the user; anything that touches the folder uses [`Self::cwd_path`].
    pub cwd: String,
}

impl Info {
    /// The session folder as a real OS path, also for a folder whose name is not UTF-8.
    pub fn cwd_path(&self) -> std::path::PathBuf {
        fuigo_paths::path_from_key(&self.cwd)
    }
}
