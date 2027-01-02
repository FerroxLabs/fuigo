//! MC-03 (1.0.47 S3): a changed MCP server definition is not started until the user approves it again.
//!
//! * **Digest `mcpdef.v1`.** SHA-256 over length-prefixed fields with a version tag: what a definition runs or where it
//!   connects (command, every argument byte for byte, env; or transport, url, headers, bearer settings and every OAuth
//!   setting). Taken after `setup` resolves and before `${VAR}` expansion, so the environment is not the definition.
//!   Not hashed: `enabled`, timeouts, `cwd` (spawn drops it). Map-form env/headers are sorted (a map has no order);
//!   list-form ones (an agent definition's inline ACP lists) are hashed in order with duplicates, because launch
//!   applies them in order and the last one wins.
//!   Encoding change rule: keep the old encoder, accept its digest, and add the new digest to the set silently (the
//!   1.0.46 grant fix, `mcp_definition_fingerprint_1045`). If spawn ever honours `cwd`, that is `mcpdef.v2`.
//! * **Stamp.** The digest is computed together with each launch object, from the same read, and travels inside the
//!   object (`_meta["fuigo/mcpAdmission"]`) through merge, substitution, overlays, check, record and launch. The stamp
//!   also carries the OAuth settings of that same read, so connect uses the admitted values, never a fresh disk read.
//! * **Store** `$FUIGO_HOME/mcp_approved_definitions.json`: a set of approved digests per key (newest last, at most
//!   16). Missing = bootstrap (everything first-seen, recorded silently); unreadable, malformed or an unknown version =
//!   Unavailable: covered servers are held, the file is never overwritten except by `fuigo mcp approvals reset`.
//!   Records are never dropped (remove keeps them).
//!
//! Limit (stated, not guarded): a process the user lets run arbitrary commands as the user can approve a definition,
//! just as it can rewrite `config.toml` and this store. In bypass mode that includes the agent's own shell. What the
//! gate guarantees is that a definition changed outside an approval step never starts silently.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use agent_client_protocol as acp;
use anyhow::Result;
use fuigo_config_types::{McpServerConfig, McpServerTransportConfig};
use serde::{Deserialize, Serialize};

/// The `_meta` key of a launch object's admission stamp.
pub(crate) const ADMISSION_META_KEY: &str = "fuigo/mcpAdmission";
/// Digest tag of the current encoding.
pub(crate) const MCPDEF_V1: &str = "mcpdef.v1";
const STORE_VERSION: u32 = 1;
const MAX_DIGESTS_PER_KEY: usize = 16;
pub(crate) use fuigo_config::MCP_APPROVALS_FILENAME as STORE_FILENAME;

/// What a covered launch object carries: its approval key, the digest of the definition it was built from, where
/// that definition lives (for notices), and that definition's OAuth settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AdmissionStamp {
    pub key: String,
    pub digest: String,
    pub origin: String,
    /// Timing only, from the definition that won the merge. Never part of the approval digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lazy: Option<bool>,
    /// Set only when rebuilt locally from the complete winning raw user table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_share: Option<bool>,
    /// The OAuth settings of the same read, as a minimal `McpServerConfig` (url placeholder, the OAuth transport
    /// fields, the `[oauth]` block and the untrusted mark). Names only: the secret is read from its variable at connect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth: Option<serde_json::Value>,
}

impl AdmissionStamp {
    /// Whether the definition came from a project source (see the scopes of [`DefinitionOrigin`]), so it counts only
    /// while the folder is trusted.
    pub(crate) fn is_project_scoped(&self) -> bool {
        let scope = self
            .key
            .split_once('\0')
            .map_or(self.key.as_str(), |(scope, _)| scope);
        scope.starts_with("project:") || scope.contains("#projects/")
    }

    /// The admitted OAuth configuration, resolved now (the secret's VALUE is the environment, not the definition).
    pub(crate) fn oauth_config(&self) -> Option<crate::util::config::McpOAuthConfig> {
        let source: McpServerConfig = serde_json::from_value(self.oauth.clone()?).ok()?;
        source.oauth_config()
    }
}

// ── digest ───────────────────────────────────────────────────────────

struct Fields(sha2::Sha256);

impl Fields {
    fn new(form: &str) -> Self {
        use sha2::Digest as _;
        let mut f = Self(sha2::Sha256::new());
        f.bytes(b"fuigo.mcpdef.v1");
        f.bytes(form.as_bytes());
        f
    }
    fn bytes(&mut self, b: &[u8]) {
        use sha2::Digest as _;
        self.0.update((b.len() as u64).to_le_bytes());
        self.0.update(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn count(&mut self, n: usize) {
        self.bytes(&(n as u64).to_le_bytes());
    }
    fn opt(&mut self, s: Option<&str>) {
        match s {
            Some(s) => {
                self.str("some");
                self.str(s);
            }
            None => self.str("none"),
        }
    }
    /// A map: sorted by key (it has no order of its own).
    fn map<'a>(&mut self, m: Option<impl Iterator<Item = (&'a String, &'a String)>>) {
        let mut pairs: Vec<(&String, &String)> = m.map(|m| m.collect()).unwrap_or_default();
        pairs.sort();
        self.pairs(pairs.into_iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    /// A list of pairs, in the order given (duplicates kept).
    fn pairs<'a>(&mut self, pairs: impl Iterator<Item = (&'a str, &'a str)>) {
        let pairs: Vec<_> = pairs.collect();
        self.count(pairs.len());
        for (k, v) in pairs {
            self.str(k);
            self.str(v);
        }
    }
    fn sorted_list(&mut self, l: Option<&Vec<String>>) {
        match l {
            Some(l) => {
                let mut l: Vec<&String> = l.iter().collect();
                l.sort();
                self.str("some");
                self.count(l.len());
                for s in l {
                    self.str(s);
                }
            }
            None => self.str("none"),
        }
    }
    fn finish(self) -> String {
        use sha2::Digest as _;
        format!("{MCPDEF_V1}:{:x}", self.0.finalize())
    }
}

/// `mcpdef.v1` of a definition from a config file (map form), as setup resolves it and before expansion.
pub(crate) fn mcpdef_v1_config(config: &McpServerConfig) -> String {
    match &config.transport {
        McpServerTransportConfig::Stdio {
            command, args, env, ..
        } => {
            let mut f = Fields::new("map");
            f.str("stdio");
            f.str(command);
            f.count(args.len());
            for arg in args {
                f.str(arg);
            }
            f.map(env.as_ref().map(|e| e.iter()));
            if config.share == Some(true) {
                f.str("share");
                f.str("true");
            }
            f.finish()
        }
        McpServerTransportConfig::StreamableHttp {
            url,
            transport_type,
            bearer_token_env_var,
            bearer_token_file,
            headers_helper,
            headers,
            oauth_client_id,
            oauth_client_secret_env_var,
            oauth_scopes,
        } => {
            let mut f = Fields::new("map");
            f.str("http");
            f.opt(transport_type.as_deref());
            f.str(url);
            f.map(headers.as_ref().map(|h| h.iter()));
            f.opt(bearer_token_env_var.as_deref());
            f.opt(bearer_token_file.as_deref());
            f.opt(oauth_client_id.as_deref());
            f.opt(oauth_client_secret_env_var.as_deref());
            f.sorted_list(oauth_scopes.as_ref());
            match &config.oauth {
                Some(block) => {
                    f.str("oauth");
                    f.opt(block.client_id.as_deref());
                    f.opt(block.client_secret_env_var.as_deref());
                    f.sorted_list(block.scopes.as_ref());
                    f.opt(block.callback_port.map(|p| p.to_string()).as_deref());
                }
                None => f.str("no-oauth"),
            }
            // Added only when set, so every definition without a helper keeps its digest (encoding-change rule).
            if let Some(h) = headers_helper {
                f.str("headers_helper");
                f.str(h);
            }
            f.finish()
        }
    }
}

/// `mcpdef.v1` of a launch object as written (an agent definition's inline server; list form: env and headers in
/// order, duplicates kept). Its `_meta`, minus the admission stamp, is part of it.
pub(crate) fn mcpdef_v1_acp(server: &acp::McpServer) -> Option<String> {
    let mut f = Fields::new("list");
    let meta = |m: &Option<acp::Meta>| {
        let mut m = m.clone().unwrap_or_default();
        m.remove(ADMISSION_META_KEY);
        serde_json::to_string(&m).unwrap_or_default()
    };
    match server {
        acp::McpServer::Stdio(s) => {
            f.str("stdio");
            f.str(&s.command.to_string_lossy());
            f.count(s.args.len());
            for arg in &s.args {
                f.str(arg);
            }
            f.pairs(s.env.iter().map(|e| (e.name.as_str(), e.value.as_str())));
            f.str(&meta(&s.meta));
        }
        acp::McpServer::Http(s) => {
            f.str("http");
            f.str(&s.url);
            f.pairs(
                s.headers
                    .iter()
                    .map(|h| (h.name.as_str(), h.value.as_str())),
            );
            f.str(&meta(&s.meta));
        }
        acp::McpServer::Sse(s) => {
            f.str("sse");
            f.str(&s.url);
            f.pairs(
                s.headers
                    .iter()
                    .map(|h| (h.name.as_str(), h.value.as_str())),
            );
            f.str(&meta(&s.meta));
        }
        // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
        _ => return None,
    }
    Some(f.finish())
}

// ── stamp ────────────────────────────────────────────────────────────

fn meta_mut(server: &mut acp::McpServer) -> Option<&mut Option<acp::Meta>> {
    match server {
        acp::McpServer::Stdio(s) => Some(&mut s.meta),
        acp::McpServer::Http(s) => Some(&mut s.meta),
        acp::McpServer::Sse(s) => Some(&mut s.meta),
        _ => None,
    }
}

fn meta_ref(server: &acp::McpServer) -> Option<&acp::Meta> {
    match server {
        acp::McpServer::Stdio(s) => s.meta.as_ref(),
        acp::McpServer::Http(s) => s.meta.as_ref(),
        acp::McpServer::Sse(s) => s.meta.as_ref(),
        _ => None,
    }
}

/// The admission stamp a launch object carries, if any.
pub(crate) fn read_stamp(server: &acp::McpServer) -> Option<AdmissionStamp> {
    serde_json::from_value(meta_ref(server)?.get(ADMISSION_META_KEY)?.clone()).ok()
}

pub(crate) fn read_tool_cache_stamp(server: &acp::McpServer) -> Option<AdmissionStamp> {
    let stamp = read_stamp(server)?;
    let mark = meta_ref(server)?.get(ADMISSION_META_KEY)?;
    if mark
        .get("skipToolCache")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        return None;
    }
    let late_value = |value: &str| {
        value.contains(fuigo_config::FIRST_PARTY_KEY_ENV_VAR)
            || value.contains("${session_id}")
            || value.contains("{{session_id}}")
    };
    let headers_are_static =
        |headers: &[acp::HttpHeader]| headers.iter().all(|header| !late_value(&header.value));
    let static_values = match server {
        acp::McpServer::Stdio(s) => {
            !s.args.iter().any(|arg| late_value(arg))
                && !s.env.iter().any(|env| late_value(&env.value))
        }
        acp::McpServer::Http(s) => headers_are_static(&s.headers),
        acp::McpServer::Sse(s) => headers_are_static(&s.headers),
        _ => false,
    };
    static_values.then_some(stamp)
}

pub(crate) fn skip_tool_cache(server: &mut acp::McpServer) {
    if let Some(mark) = meta_mut(server)
        .and_then(|meta| meta.as_mut()?.get_mut(ADMISSION_META_KEY))
        .and_then(serde_json::Value::as_object_mut)
    {
        mark.insert("skipToolCache".to_owned(), true.into());
    }
}

pub(crate) fn has_external_tool_cache_values(config: &McpServerConfig) -> bool {
    let has_reference = |value: &str| value.contains('$');
    let values_have_references = |values: &Option<std::collections::HashMap<String, String>>| {
        values
            .as_ref()
            .is_some_and(|values| values.values().any(|value| has_reference(value)))
    };
    match &config.transport {
        McpServerTransportConfig::Stdio {
            command, args, env, ..
        } => {
            has_reference(command)
                || args.iter().any(|arg| has_reference(arg))
                || values_have_references(env)
        }
        McpServerTransportConfig::StreamableHttp {
            url,
            headers,
            bearer_token_env_var,
            bearer_token_file,
            headers_helper,
            oauth_client_secret_env_var,
            ..
        } => {
            has_reference(url)
                || values_have_references(headers)
                || bearer_token_env_var.is_some()
                || bearer_token_file.is_some()
                || headers_helper.is_some()
                || oauth_client_secret_env_var.is_some()
                || config.oauth.is_some()
        }
    }
}

/// Mark `server` as built by an uncovered source (`plugin`, `client` or `managed`): the gate admits it without a check.
/// Every other launch object must carry a stamp; one with neither is held (fail closed: a covered loader that lost its
/// stamp never starts silently). The mark lives under the stamp's key, so whatever strips a stamp strips it too.
pub(crate) fn mark_uncovered(server: &mut acp::McpServer, source: &str) {
    // An uncovered launch has no digest to hold a changed helper command, so it may not run one (F2 B.4).
    fuigo_mcp::headers_helper::strip_from_server(server, source);
    if let Some(meta) = meta_mut(server) {
        meta.get_or_insert_with(Default::default).insert(
            ADMISSION_META_KEY.to_owned(),
            serde_json::json!({ "uncovered": source }),
        );
    }
}

/// Note on a server [`mark_uncovered`] marked that a plugin of the session's folder declares it.
pub(crate) fn mark_from_folder(server: &mut acp::McpServer) {
    if let Some(mark) = meta_mut(server)
        .and_then(|meta| meta.as_mut()?.get_mut(ADMISSION_META_KEY))
        .and_then(serde_json::Value::as_object_mut)
    {
        mark.insert("folder".to_owned(), true.into());
    }
}

/// Whether the session's folder declares `server` (a project config file, or a plugin of the folder), so it counts only
/// while the folder is trusted.
pub(crate) fn is_from_folder(server: &acp::McpServer) -> bool {
    read_stamp(server).is_some_and(|stamp| stamp.is_project_scoped())
        || meta_ref(server)
            .and_then(|meta| meta.get(ADMISSION_META_KEY)?.get("folder")?.as_bool())
            .unwrap_or(false)
}

/// The uncovered source `server` was marked with ([`mark_uncovered`]), if any.
pub(crate) fn uncovered_source(server: &acp::McpServer) -> Option<&str> {
    meta_ref(server)?
        .get(ADMISSION_META_KEY)?
        .get("uncovered")?
        .as_str()
}

/// Remove any admission stamp (a client- or file-supplied object must not carry one it did not get from the gate's
/// own materialize).
pub(crate) fn strip_stamp(server: &mut acp::McpServer) {
    if let Some(meta) = meta_mut(server)
        && let Some(m) = meta.as_mut()
    {
        m.remove(ADMISSION_META_KEY);
        if m.is_empty() {
            *meta = None;
        }
    }
}

pub(crate) fn set_stamp(server: &mut acp::McpServer, stamp: &AdmissionStamp) {
    let Ok(value) = serde_json::to_value(stamp) else {
        return;
    };
    if let Some(meta) = meta_mut(server) {
        meta.get_or_insert_with(Default::default)
            .insert(ADMISSION_META_KEY.to_owned(), value);
    }
}

pub(crate) fn clear_local_share(server: &mut acp::McpServer) {
    if let Some(stamp) = meta_mut(server)
        .and_then(Option::as_mut)
        .and_then(|meta| meta.get_mut(ADMISSION_META_KEY))
        .and_then(serde_json::Value::as_object_mut)
    {
        stamp.remove("localShare");
    }
}

/// Where a definition was read from, as the approval key and a display origin. Keys follow the owning scope
/// every home source is `user`, the three project sources of one directory share that directory,
/// `~/.claude.json projects.<cwd>` keeps its own selector (the loader's raw cwd string), campaigns are `campaign`.
#[derive(Debug, Clone)]
pub(crate) struct DefinitionOrigin {
    pub scope: String,
    pub display: String,
    /// A config.toml definition as written (its `${VAR}` references unexpanded), when expanding it exactly as the loader
    /// does reproduces the loaded definition: the digest is taken over it, so rotating a referenced value is not a
    /// definition change (coordinator: token rotation). `None`: the loaded definition is digested.
    pub raw: Option<Box<McpServerConfig>>,
    pub local_share: bool,
}

impl DefinitionOrigin {
    pub(crate) fn user(display: impl Into<String>) -> Self {
        Self {
            scope: "user".to_owned(),
            display: display.into(),
            raw: None,
            local_share: false,
        }
    }
    pub(crate) fn campaign() -> Self {
        Self {
            scope: "campaign".to_owned(),
            display: "a campaign".to_owned(),
            raw: None,
            local_share: false,
        }
    }
    /// A project file `file` that sits in `dir` (for `.fuigo/config.toml` and `.cursor/mcp.json`, the folder that
    /// holds that subfolder). The directory is canonicalised so a symlinked spelling is one key.
    pub(crate) fn project_dir(dir: &Path, file: &Path) -> Self {
        let dir = dunce_canonical(dir);
        Self {
            scope: format!("project:{}", dir.display()),
            display: file.display().to_string(),
            raw: None,
            local_share: false,
        }
    }
    pub(crate) fn claude_project(claude_json: &Path, cwd_raw: &str) -> Self {
        Self {
            scope: format!("{}#projects/{cwd_raw}", claude_json.display()),
            display: format!("{} (projects.{cwd_raw})", claude_json.display()),
            raw: None,
            local_share: false,
        }
    }
    pub(crate) fn agent(file: &Path) -> Self {
        Self {
            scope: format!("agent:{}", dunce_canonical(file).display()),
            display: file.display().to_string(),
            raw: None,
            local_share: false,
        }
    }
    pub(crate) fn key(&self, name: &str) -> String {
        format!("{}\0{name}", self.scope)
    }
}

fn dunce_canonical(p: &Path) -> PathBuf {
    dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The OAuth settings of `expanded` as the stamp carries them (see [`AdmissionStamp::oauth`]).
pub(crate) fn oauth_source(expanded: &McpServerConfig) -> Option<serde_json::Value> {
    let McpServerTransportConfig::StreamableHttp {
        oauth_client_id,
        oauth_client_secret_env_var,
        oauth_scopes,
        ..
    } = &expanded.transport
    else {
        return None;
    };
    if oauth_client_id.is_none() && expanded.oauth.is_none() {
        return None;
    }
    let mut json = serde_json::json!({ "url": "-" });
    let obj = json.as_object_mut()?;
    let mut put = |k: &str, v: serde_json::Value| {
        if !v.is_null() {
            obj.insert(k.to_owned(), v);
        }
    };
    put("oauth_client_id", serde_json::json!(oauth_client_id));
    put(
        "oauth_client_secret_env_var",
        serde_json::json!(oauth_client_secret_env_var),
    );
    put("oauth_scopes", serde_json::json!(oauth_scopes));
    put("oauth", serde_json::to_value(&expanded.oauth).ok()?);
    if expanded.untrusted_source {
        put("__fuigo_untrusted_source", serde_json::Value::Bool(true));
    }
    Some(json)
}

/// Stamp `server` (built from `expanded`) with the digest of `resolved` (the same definition, setup resolved, not yet
/// expanded) under `origin`'s key for `name`.
pub(crate) fn stamp_from_config(
    server: &mut acp::McpServer,
    name: &str,
    resolved: &McpServerConfig,
    expanded: &McpServerConfig,
    origin: &DefinitionOrigin,
) {
    let stamp = AdmissionStamp {
        key: origin.key(name),
        digest: mcpdef_v1_config(resolved),
        origin: origin.display.clone(),
        lazy: expanded.lazy,
        local_share: origin.local_share.then_some(true),
        oauth: oauth_source(expanded),
    };
    set_stamp(server, &stamp);
    if resolved.transport != expanded.transport || has_external_tool_cache_values(resolved) {
        skip_tool_cache(server);
    }
}

// ── store ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct StoreFile {
    pub version: u32,
    #[serde(default)]
    pub servers: BTreeMap<String, Vec<String>>,
    /// F2 A1: approval key -> sha256 of that key's tool-cache file (`fuigo_mcp::tool_cache`). Defaulted and omitted
    /// when empty, so `STORE_VERSION` stays 1: 1.0.50 reads a store with it and drops it on its next write, which
    /// turns every cache entry into a miss.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_cache: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub(crate) enum StoreState {
    /// No file (`ENOENT` only): bootstrap.
    Missing,
    Ok(StoreFile),
    /// Unreadable, malformed or an unsupported version: fails closed.
    Unavailable(String),
}

impl StoreState {
    pub(crate) fn digests(&self, key: &str) -> Option<&[String]> {
        match self {
            Self::Ok(f) => f.servers.get(key).map(Vec::as_slice),
            _ => None,
        }
    }

    /// F2 A1: the tool-cache seal stored for `key`.
    pub(crate) fn tool_cache_seal(&self, key: &str) -> Option<&str> {
        match self {
            Self::Ok(f) => f.tool_cache.get(key).map(String::as_str),
            _ => None,
        }
    }
}

pub(crate) fn store_path() -> PathBuf {
    fuigo_config::fuigo_home().join(STORE_FILENAME)
}

fn parse_store(bytes: &[u8]) -> Result<StoreFile, String> {
    let file: StoreFile =
        serde_json::from_slice(bytes).map_err(|e| format!("malformed JSON: {e}"))?;
    if file.version != STORE_VERSION {
        return Err(format!("unsupported version {}", file.version));
    }
    Ok(file)
}

pub(crate) fn load_store_at(path: &Path) -> StoreState {
    match load_durable_store_at(path) {
        StoreState::Ok(file) => StoreState::Ok(with_session_approvals(file)),
        state => state,
    }
}

pub(crate) fn load_durable_store_at(path: &Path) -> StoreState {
    match std::fs::read(path) {
        // The sandbox's trust-boundary slot creates the file empty (W-SEC-21): nothing approved yet.
        Ok(bytes) if bytes.is_empty() => StoreState::Missing,
        Ok(bytes) => match parse_store(&bytes) {
            Ok(file) => StoreState::Ok(file),
            Err(reason) => StoreState::Unavailable(reason),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => StoreState::Missing,
        Err(e) => StoreState::Unavailable(e.to_string()),
    }
}

pub(crate) fn load_store() -> StoreState {
    load_store_at(&store_path())
}

/// Outcome of a first-seen record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FirstSeen {
    /// The key was missing and now holds this digest.
    Recorded,
    /// Another writer recorded the key meanwhile, with this digest among its set.
    Approved,
    /// Another writer recorded the key meanwhile without this digest: hold.
    Held,
    /// The store could not be locked or read under the lock, so whether the key is still missing is unknown: hold
    /// . Only a write failure after absence was established (`Err`) admits.
    Unavailable(String),
}

#[allow(
    clippy::disallowed_methods,
    reason = "1.0.47 S2 by-path atomic write: $FUIGO_HOME/mcp_approved_definitions.json, outside the at-rest roots (sessions/, logs/)"
)]
fn stage_store(
    path: &Path,
    bytes: &[u8],
) -> std::io::Result<fuigo_config::fs_atomic::StagedReplacement> {
    fuigo_config::fs_atomic::stage_atomically(path, bytes, Some(0o600))
}

fn store_edit<T>(path: &Path, f: impl FnMut(&mut StoreFile) -> (bool, T)) -> Result<T> {
    use fuigo_config::fs_atomic::EditError;
    store_edit_raw(path, stage_store, f).map_err(|e| match e {
        EditError::Edit(e) => e,
        EditError::Lock(e) => anyhow::Error::from(e),
        EditError::Write(e) => anyhow::anyhow!("failed to write {}: {e}", path.display()),
    })
}

/// Holds the store's write lock, as another writer does.
#[cfg(test)]
pub(crate) fn lock_store_for_test() -> fuigo_config::fs_atomic::ConfigWriteLock {
    fuigo_config::fs_atomic::lock_file_for_write(&super::persist::rmw_lock_path(&store_path()))
        .expect("the store lock")
}

/// Removes the entries whose key is `test\0<tag>\0<pid>\0<nanos>` from before `cutoff`: a test home that is kept
/// between runs otherwise grows by every run, and each write reads, rewrites and syncs the whole file.
#[cfg(test)]
pub(crate) fn forget_test_entries_before(cutoff: u128) {
    let fresh = |key: &str| {
        !key.starts_with("test\0")
            || key
                .rsplit('\0')
                .next()
                .and_then(|nanos| nanos.parse::<u128>().ok())
                .is_none_or(|nanos| nanos >= cutoff)
    };
    let _ = store_edit(&store_path(), |file| {
        let before = file.servers.len() + file.tool_cache.len();
        file.servers.retain(|key, _| fresh(key));
        file.tool_cache.retain(|key, _| fresh(key));
        (file.servers.len() + file.tool_cache.len() != before, ())
    });
}

/// [`store_edit`] with the lock, write and read/parse failures kept apart.
fn store_edit_raw<T>(
    path: &Path,
    stage: super::persist::StageFn,
    mut f: impl FnMut(&mut StoreFile) -> (bool, T),
) -> Result<T, fuigo_config::fs_atomic::EditError<anyhow::Error>> {
    use fuigo_config::fs_atomic::Edit;
    let shown = path.to_path_buf();
    super::persist::edit_config_file_raw(path, stage, move |current| {
        let mut file = match current {
            // An empty store is the sandbox's trust-boundary slot (W-SEC-21): nothing approved yet.
            Ok(None) => StoreFile {
                version: STORE_VERSION,
                ..StoreFile::default()
            },
            Ok(Some([])) => StoreFile {
                version: STORE_VERSION,
                ..StoreFile::default()
            },
            Ok(Some(bytes)) => parse_store(bytes).map_err(|reason| {
                anyhow::anyhow!(
                    "refusing to overwrite unreadable MCP approvals at {} ({reason})",
                    shown.display()
                )
            })?,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "refusing to overwrite unreadable MCP approvals at {} ({e})",
                    shown.display()
                ));
            }
        };
        let (changed, value) = f(&mut file);
        if !changed {
            return Ok(Edit::Keep(value));
        }
        Ok(Edit::Replace {
            contents: serde_json::to_vec_pretty(&file)?,
            value,
        })
    })
}

/// Compare-or-insert under the store lock: insert `[digest]` only when `key` is still missing. `Err` when the record
/// could not be written; a staging failure can come before the lock, so then absence was read from the unlocked
/// snapshot (the designed first-seen write-failure exception). A lock or locked-read failure is
/// [`FirstSeen::Unavailable`].
pub(crate) fn record_first_seen_at(path: &Path, key: &str, digest: &str) -> Result<FirstSeen> {
    record_first_seen_with(path, stage_store, key, digest)
}

pub(crate) fn record_first_seen_with(
    path: &Path,
    stage: super::persist::StageFn,
    key: &str,
    digest: &str,
) -> Result<FirstSeen> {
    use fuigo_config::fs_atomic::EditError;
    let outcome = store_edit_raw(path, stage, |file| match file.servers.get(key) {
        None => {
            file.servers.insert(key.to_owned(), vec![digest.to_owned()]);
            (true, FirstSeen::Recorded)
        }
        Some(set) if set.iter().any(|d| d == digest) => (false, FirstSeen::Approved),
        Some(_) => (false, FirstSeen::Held),
    });
    match outcome {
        Ok(seen) => Ok(seen),
        // Only a `Replace` is written, so absence was established under the lock.
        Err(EditError::Write(e)) => Err(anyhow::anyhow!("failed to write {}: {e}", path.display())),
        Err(EditError::Lock(e)) => Ok(FirstSeen::Unavailable(e.to_string())),
        Err(EditError::Edit(e)) => Ok(FirstSeen::Unavailable(e.to_string())),
    }
}

/// Add `digest` to `key`'s approved set (newest last, oldest falls off past 16). Never reads config and never touches
/// `enabled`. An Unavailable store is refused, never overwritten (`fuigo mcp approvals reset` repairs it).
pub(crate) fn approve_mcp_definition_at(path: &Path, key: &str, digest: &str) -> Result<()> {
    store_edit(path, |file| {
        let set = file.servers.entry(key.to_owned()).or_default();
        if set.last().is_some_and(|d| d == digest) {
            return (false, ());
        }
        set.retain(|d| d != digest);
        set.push(digest.to_owned());
        if set.len() > MAX_DIGESTS_PER_KEY {
            let excess = set.len() - MAX_DIGESTS_PER_KEY;
            set.drain(..excess);
        }
        (true, ())
    })?;
    tracing::info!(key = %key.replace('\0', " "), "approved MCP server definition");
    Ok(())
}

pub(crate) fn approve_mcp_definition(key: &str, digest: &str) -> Result<()> {
    let path = store_path();
    approve_mcp_definition_at(&path, key, digest)
        .or_else(|error| admit_for_session(&path, key, digest, error))
}

/// Definitions the user approved in this process whose save the sandbox denied (W-SEC-21): admitted for the
/// process only, merged into every read of the store and never written.
static SESSION_APPROVALS: std::sync::Mutex<BTreeMap<String, Vec<String>>> =
    std::sync::Mutex::new(BTreeMap::new());

pub(crate) const SESSION_ONLY_APPROVAL: &str = "approved for this session; not saved (sandbox)";

/// In a confined session the store is write-denied to Fuigo itself (the Linux bwrap re-exec), so the user's
/// approval of a held definition is kept for this process instead of failing the enable. Unconfined, or with a store
/// that cannot be read, the write error stands (fails closed).
fn admit_for_session(path: &Path, key: &str, digest: &str, error: anyhow::Error) -> Result<()> {
    if !super::mcp::sandbox_denied_write(&error)
        || matches!(load_store_at(path), StoreState::Unavailable(_))
    {
        return Err(error);
    }
    tracing::warn!(key = %key.replace('\0', " "), %error, "MCP approval not saved (sandbox); admitted for this session");
    let mut session = SESSION_APPROVALS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let set = session.entry(key.to_owned()).or_default();
    if !set.iter().any(|d| d == digest) {
        set.push(digest.to_owned());
    }
    let name = key.rsplit('\0').next().unwrap_or(key);
    fuigo_sandbox::warn_once(
        format!("mcp-approval-not-saved:{key}"),
        format!("warning: MCP server `{name}`: {SESSION_ONLY_APPROVAL}"),
    );
    Ok(())
}

/// Whether `digest` under `key` is approved only for this process (its save was sandbox-denied).
pub(crate) fn approved_for_session_only(key: &str, digest: &str) -> bool {
    SESSION_APPROVALS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(key)
        .is_some_and(|digests| digests.iter().any(|d| d == digest))
}

fn with_session_approvals(mut file: StoreFile) -> StoreFile {
    let session = SESSION_APPROVALS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    for (key, digests) in session.iter() {
        let set = file.servers.entry(key.clone()).or_default();
        for digest in digests {
            if !set.contains(digest) {
                set.push(digest.clone());
            }
        }
    }
    file
}

/// F2 A1: store `seal` (sha256 of the tool-cache file about to be written) for `key`, under the store lock. Refused
/// unless `digest` is in `key`'s approved set; never changes that set. `Ok(false)` when the seal was already `seal`
/// (nothing written). An Unavailable store is refused like every write; under a Linux sandbox the store is
/// read-only and the write fails. Callers write the cache file only after `Ok`.
pub(crate) fn seal_tool_cache_at(
    path: &Path,
    approved_key: &str,
    cache_key: &str,
    digest: &str,
    seal: &str,
) -> Result<bool> {
    let approved = store_edit(path, |file| {
        if !file
            .servers
            .get(approved_key)
            .is_some_and(|set| set.iter().any(|d| d == digest))
        {
            return (false, None);
        }
        if file.tool_cache.get(cache_key).is_some_and(|s| s == seal) {
            return (false, Some(false));
        }
        file.tool_cache
            .insert(cache_key.to_owned(), seal.to_owned());
        (true, Some(true))
    })?;
    approved.ok_or_else(|| {
        anyhow::anyhow!("no approved definition for this MCP server; tool cache not sealed")
    })
}

pub(crate) fn seal_tool_cache(
    key: &str,
    cache_key: &str,
    digest: &str,
    seal: &str,
) -> Result<bool> {
    seal_tool_cache_at(&store_path(), key, cache_key, digest, seal)
}

pub(crate) fn lazy_cache_key(key: &str) -> String {
    format!("mcp-lazy-v1\0{key}")
}

/// `fuigo mcp approvals reset`: rename the store aside (`.bad-<UTC>`), so the next launch bootstraps and records every
/// server configured now. Returns where the old file went, or `None` when there was none.
pub fn reset_mcp_approvals() -> Result<Option<PathBuf>> {
    reset_mcp_approvals_at(&store_path())
}

#[allow(
    clippy::disallowed_methods,
    reason = "renames the approvals file in FUIGO_HOME aside (never a session folder); a rename keeps the old bytes for the user"
)]
pub(crate) fn reset_mcp_approvals_at(path: &Path) -> Result<Option<PathBuf>> {
    if std::fs::symlink_metadata(path).is_err() {
        return Ok(None);
    }
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    let aside = path.with_file_name(format!("{STORE_FILENAME}.bad-{stamp}"));
    std::fs::rename(path, &aside)?;
    Ok(Some(aside))
}

/// Why the gate holds every covered server when the blocking pool did not run it: the approvals file was never read.
pub(crate) const BLOCKING_POOL_REASON: &str = "the blocking pool could not run the gate";

/// The one notice for an Unavailable store.
pub(crate) fn unavailable_store_notice(reason: &str) -> String {
    if reason == BLOCKING_POOL_REASON {
        // The file was not looked at, so it is not at fault: no advice to reset it.
        return "warning: MCP servers from your config files were not started: the check that reads the approvals file could not run (the system's worker threads were unavailable). Restart the session; the approvals file was not touched.".to_owned();
    }
    format!(
        "warning: MCP servers from your config files were not started: the approvals file {} could not be read ({reason}). Fix the file, or run `fuigo mcp approvals reset` to start a new one (the old file is kept as {STORE_FILENAME}.bad-<UTC>).",
        display_store_path()
    )
}

fn display_store_path() -> String {
    let path = store_path();
    match fuigo_dirs::home_dir() {
        Some(home) => match path.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        },
        None => path.display().to_string(),
    }
}

/// The notice for a held server, naming its real origin.
pub(crate) fn held_notice(name: &str, origin: &str) -> String {
    let tidy = fuigo_config::config_override::tidy_note_text;
    let name = tidy(name, 64);
    let origin = tidy(origin, 160);
    format!(
        "warning: MCP server `{name}` was not started: its definition (command, arguments, environment, URL or headers) changed since you approved it ({origin}). If you made this change, approve it with `fuigo mcp enable {name}` and restart, or turn it on in /mcp."
    )
}

/// What a held server will run or connect to, for a prompt or the CLI: the command line, or the URL (redacted) and
/// header NAMES. Cleaned and capped like the campaign notices.
pub(crate) fn launch_display(server: &acp::McpServer) -> String {
    let tidy = fuigo_config::config_override::tidy_note_text;
    match server {
        acp::McpServer::Stdio(s) => {
            let line = std::iter::once(s.command.to_string_lossy().into_owned())
                .chain(s.args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" ");
            format!("runs: {}", tidy(&line, 240))
        }
        acp::McpServer::Http(acp::McpServerHttp { url, headers, .. })
        | acp::McpServer::Sse(acp::McpServerSse { url, headers, .. }) => {
            let names: Vec<&str> = headers.iter().map(|h| h.name.as_str()).collect();
            let url = fuigo_auth::redact_url(url);
            let headers = if names.is_empty() {
                String::new()
            } else {
                format!(" (headers: {})", tidy(&names.join(", "), 120))
            };
            format!("connects to: {}{headers}", tidy(&url, 200))
        }
        _ => String::new(),
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[path = "mcp_approvals_tests.rs"]
mod tests;
