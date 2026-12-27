use agent_client_protocol as acp;
use fuigo_shell::models::canonical_model_id as canonical_model;
use fuigo_shell::sampling::types::{
    ModelNotice, ReasoningEffort, ReasoningEffortOption, parse_context_window_meta,
    parse_context_windows_meta, parse_model_notice_meta, parse_reasoning_effort_meta,
    parse_reasoning_efforts_meta, supports_reasoning_effort_meta,
};
use indexmap::IndexMap;
use std::collections::HashMap;

use crate::slash::commands::effort_levels::legacy_effort_options;

/// Why an effort token could not be applied to a model.
/// Shared by `/effort`, the CLI deferred switch, and headless so they classify the same input identically and differ only in how they report the error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EffortTokenError {
    /// The target model does not advertise `supportsReasoningEffort`.
    Unsupported,
    /// The token is neither a menu id nor a canonical value offered by this model's menu.
    /// `offered` lists only the option ids this model's menu accepts, so `none`/`minimal` are not advertised when the model does not offer them.
    UnknownToken { token: String, offered: Vec<String> },
    /// No active model to resolve the effort against.
    NoActiveModel,
}

impl EffortTokenError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Unsupported => "current model does not support reasoning effort".to_string(),
            Self::UnknownToken { token, offered } => {
                if offered.is_empty() {
                    format!(
                        "unknown effort level '{token}'; this model has no selectable effort levels"
                    )
                } else {
                    format!(
                        "unknown effort level '{token}'; use one of: {}",
                        offered.join(", ")
                    )
                }
            }
            Self::NoActiveModel => "no active model to apply effort to".to_string(),
        }
    }
}

/// The route label in a model's `meta`, as the agent attached it.
pub(crate) fn route_label_of(info: &acp::ModelInfo) -> Option<String> {
    info.meta
        .as_ref()?
        .get(fuigo_shell::agent::config::ROUTE_META_KEY)?
        .get("label")?
        .as_str()
        .map(str::to_owned)
}

/// The short route badge in a model's `meta` ("included in your Grok subscription", "your OpenAI key").
/// Flux Router routes carry none (that is the wire shape every client already assumes).
pub(crate) fn route_badge_of(info: &acp::ModelInfo) -> Option<String> {
    info.meta
        .as_ref()?
        .get(fuigo_shell::agent::config::ROUTE_META_KEY)?
        .get("badge")?
        .as_str()
        .map(str::to_owned)
}

/// The route label of a model that carries none: Flux Router is the unmarked route on the wire.
pub(crate) const FLUX_ROUTE_LABEL: &str = "Flux Router";
/// `meta` flag on an entry this client made up for a model the engine named but the catalogue does not list.
pub(crate) const OUTSIDE_CATALOG_META_KEY: &str = "outsideCatalog";
/// The badge of a model that carries none.
pub(crate) const FLUX_ROUTE_BADGE: &str = "via Flux Router";

/// The badge every list shows for a model, `/model` and the welcome "Pick a model:" page alike: the primary
/// ranked route's, else the single route's, else Flux Router's (the unmarked route). One function, so the two
/// lists cannot disagree and a list of only Flux models still says so on every row.
pub(crate) fn badge_of(info: &acp::ModelInfo) -> String {
    routes_of(info)
        .first()
        .map(|r| r.badge.clone())
        .or_else(|| route_badge_of(info))
        .unwrap_or_else(|| FLUX_ROUTE_BADGE.to_owned())
}

/// How a route reaches its model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteKind {
    Flux,
    Subscription,
    Key,
}

impl RouteKind {
    /// From the badge the agent wrote ("via Flux Router", "included in your …", "your … key").
    fn of_badge(badge: &str) -> Self {
        if badge == FLUX_ROUTE_BADGE {
            Self::Flux
        } else if badge.starts_with("included in your ") {
            Self::Subscription
        } else {
            Self::Key
        }
    }
}

/// FluxRouter's own entries by canonical model (see [`ModelState::flux_index`]).
pub(crate) type FluxIndex = HashMap<String, acp::ModelId>;

/// The route row text for FluxRouter when the user is not signed in to it.
pub(crate) const FLUX_SIGNED_OUT: &str = "FluxRouter \u{2014} sign in with fuigo login (API key)";

/// One way of reaching a model, as the agent ranked it (`meta.routes`, best first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RouteMeta {
    pub key: String,
    pub label: String,
    pub badge: String,
    pub reason: String,
    /// What is typed after `via` to pick this route.
    pub word: String,
    pub ready: bool,
    pub kind: RouteKind,
}

impl RouteMeta {
    /// The route's name on a model row. `level` 0 is the full name; higher levels abbreviate to fit:
    /// 1 shortens a subscription to "Subscription", 2 also drops "key" after a long provider name,
    /// 3 after every provider name, 4 shortens the subscription to "Sub.", 5 FluxRouter to "Flux".
    pub(crate) fn short_name(&self, level: u8) -> String {
        match self.kind {
            RouteKind::Flux if level >= 5 && self.ready => "Flux".to_owned(),
            RouteKind::Flux if level >= 5 => "Flux (not signed in)".to_owned(),
            RouteKind::Flux if self.ready => "FluxRouter".to_owned(),
            RouteKind::Flux => "FluxRouter (not signed in)".to_owned(),
            RouteKind::Subscription if level == 0 => self.label.clone(),
            RouteKind::Subscription if level < 4 => "Subscription".to_owned(),
            RouteKind::Subscription => "Sub.".to_owned(),
            RouteKind::Key => {
                let name = self.label.split(" from ").next().unwrap_or(&self.label);
                match name.strip_suffix(" key") {
                    Some(provider) if level >= 3 || (level == 2 && provider.len() > 6) => {
                        provider.to_owned()
                    }
                    _ => name.to_owned(),
                }
            }
        }
    }

    /// The row for this route when choosing one: what using it means, never another route's name.
    pub(crate) fn choice_text(&self) -> String {
        match self.kind {
            RouteKind::Flux if self.ready => "FluxRouter".to_owned(),
            RouteKind::Flux => FLUX_SIGNED_OUT.to_owned(),
            RouteKind::Subscription => format!("{} (no per-token charge)", self.label),
            RouteKind::Key => match self.label.split_once(" from ") {
                Some((name, var)) => format!("{name} (billed, from {var})"),
                None => format!("{} (billed)", self.label),
            },
        }
    }
}

/// The bundled catalogue's FluxRouter models as `(entry id, canonical model)`: known without signing in
/// and without a network call. Their entry ids (`gpt-5`, `claude-opus`) are not the model ids.
fn bundled_flux_models() -> &'static [(String, String)] {
    static BUNDLED: std::sync::LazyLock<Vec<(String, String)>> = std::sync::LazyLock::new(|| {
        let root: serde_json::Value =
            serde_json::from_str(fuigo_shell::models::DEFAULT_MODELS_JSON).unwrap_or_default();
        root.get("models")
            .and_then(|m| m.as_array())
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let id = m.get("id")?.as_str()?;
                let model = m.get("model")?.as_str()?;
                model
                    .starts_with("flux-pinned-")
                    .then(|| (id.to_owned(), canonical_model(model)))
            })
            .collect()
    });
    &BUNDLED
}

/// The name a row shows: the entry's name without the route the agent appended to it
/// ("gpt-6.2-astra (ChatGPT subscription)" is "gpt-6.2-astra"). Only a suffix naming the entry's own
/// route is dropped.
pub(crate) fn bare_name_of(info: &acp::ModelInfo) -> &str {
    let name = info.name.as_str();
    let Some(label) = route_label_of(info) else {
        return name;
    };
    if let Some((base, inner)) = name
        .strip_suffix(')')
        .and_then(|stem| stem.rsplit_once(" ("))
        && !base.trim().is_empty()
        && !inner.is_empty()
        && label
            .to_ascii_lowercase()
            .starts_with(&inner.to_ascii_lowercase())
    {
        return base;
    }
    name
}

/// The ranked routes in a model's `meta`. Empty for a model the agent did not rank.
pub(crate) fn routes_of(info: &acp::ModelInfo) -> Vec<RouteMeta> {
    let Some(list) = info
        .meta
        .as_ref()
        .and_then(|m| m.get("routes"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    let text =
        |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_owned);
    list.iter()
        .filter_map(|r| {
            let badge = text(r, "badge")?;
            Some(RouteMeta {
                key: text(r, "key")?,
                label: text(r, "label")?,
                kind: RouteKind::of_badge(&badge),
                badge,
                reason: text(r, "reason").unwrap_or_default(),
                word: text(r, "word")?,
                ready: r.get("ready").and_then(|x| x.as_bool()).unwrap_or(true),
            })
        })
        .collect()
}

/// The primary entry's key when this entry is an alternate route to the same model.
pub(crate) fn alt_route_of(info: &acp::ModelInfo) -> Option<String> {
    info.meta
        .as_ref()?
        .get("altRouteOf")?
        .as_str()
        .map(str::to_owned)
}

/// What to connect before this model can be used (`meta.connect`), when no route is ready.
pub(crate) fn connect_hint(info: &acp::ModelInfo) -> Option<String> {
    info.meta
        .as_ref()?
        .get("connect")?
        .as_str()
        .map(str::to_owned)
}

/// A model that some route reaches now: what the welcome "Pick a model:" list shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsableModel {
    pub id: acp::ModelId,
    pub name: String,
    /// "via Flux Router", "included in your Grok subscription", "your OpenAI key".
    pub badge: String,
}

/// Per-agent model state.
#[derive(Debug, Clone, Default)]
pub struct ModelState {
    pub available: IndexMap<acp::ModelId, acp::ModelInfo>,
    pub current: Option<acp::ModelId>,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// External override for the context window size (tokens).
    /// When set, `get_context_window()` returns this instead of reading from the current model's metadata.
    /// Used for subagent views where SubagentProgress reports the actual window size.
    context_window_override: Option<u64>,
    /// The window the session selected with `/context-window`; `None` means the model default.
    pub(crate) context_window_selection: Option<u64>,
    /// Set when a `ModelChanged` arrives while a local switch is in flight, so its completion keeps the broadcast selection.
    pub(crate) model_changed_during_switch: bool,
}

impl ModelState {
    pub fn is_empty(&self) -> bool {
        self.available.is_empty()
    }

    /// Display name for the current model.
    pub fn current_model_name(&self) -> Option<String> {
        let current = self.current.as_ref()?;
        if let Some(model_info) = self.available.get(current) {
            Some(model_info.name.clone())
        } else {
            Some(current.0.to_string())
        }
    }

    /// The route Fuigo uses for the current model ("Grok subscription", "Flux Router"), from the
    /// `route` the agent attached to the model. `None` when the agent did not say.
    pub fn current_route_label(&self) -> Option<String> {
        let current = self.current.as_ref()?;
        // A listed model with no route in its `meta` is on Flux Router (the unmarked route): the status line
        // names it too. A model the list does not know stays unnamed; no route is invented for it.
        let info = self.available.get(current)?;
        if let Some(label) = route_label_of(info) {
            return Some(label);
        }
        let outside = info
            .meta
            .as_ref()
            .is_some_and(|m| m.contains_key(OUTSIDE_CATALOG_META_KEY));
        (!outside).then(|| FLUX_ROUTE_LABEL.to_owned())
    }

    /// The entry of `name` (a display name or id) that uses the route typed as `word` (`flux`, `grok`, ...).
    /// `Err` lists the route words the model has, so the error can say what is available.
    pub(crate) fn resolve_route(&self, name: &str, word: &str) -> Result<RouteMeta, Vec<String>> {
        let Some(id) = self.resolve_picker_name(name) else {
            return Err(Vec::new());
        };
        // `name` may match an alternate entry; the routes live on the primary one.
        let routes = self.routes_for(&self.primary_of(&id));
        let word = word.trim().to_ascii_lowercase();
        match routes.iter().find(|r| r.word == word) {
            Some(r) => Ok(r.clone()),
            None => Err(routes.into_iter().map(|r| r.word).collect()),
        }
    }

    /// Every route to the model listed as `id`, best first: the agent's ranked routes (or the entry's
    /// own single route), plus FluxRouter when it lists the same model as an entry of its own. That
    /// entry is then shown on this row, not as a row of its own (see [`Self::flux_hosts`]).
    pub(crate) fn routes_for(&self, id: &acp::ModelId) -> Vec<RouteMeta> {
        self.routes_with(id, &self.flux_index())
    }

    /// [`Self::routes_for`] with the FluxRouter entries already indexed (one pass for a whole list).
    pub(crate) fn routes_with(&self, id: &acp::ModelId, flux: &FluxIndex) -> Vec<RouteMeta> {
        let Some(info) = self.available.get(id) else {
            return Vec::new();
        };
        let mut routes = routes_of(info);
        if routes.is_empty() {
            let label = route_label_of(info).unwrap_or_else(|| FLUX_ROUTE_LABEL.to_owned());
            let badge = badge_of(info);
            let kind = RouteKind::of_badge(&badge);
            let word = match kind {
                RouteKind::Flux => "flux".to_owned(),
                _ => label
                    .split_whitespace()
                    .next()
                    .unwrap_or("route")
                    .to_ascii_lowercase(),
            };
            routes.push(RouteMeta {
                key: id.0.to_string(),
                label,
                badge,
                reason: connect_hint(info).unwrap_or_default(),
                word,
                ready: connect_hint(info).is_none(),
                kind,
            });
        }
        let sibling = (!routes.iter().any(|r| r.kind == RouteKind::Flux))
            .then(|| {
                routes
                    .iter()
                    .find_map(|r| flux.get(&canonical_model(&r.key)).cloned())
            })
            .flatten();
        if let Some(flux) = sibling {
            let hint = self.available.get(&flux).and_then(connect_hint);
            routes.push(RouteMeta {
                key: flux.0.to_string(),
                label: FLUX_ROUTE_LABEL.to_owned(),
                badge: FLUX_ROUTE_BADGE.to_owned(),
                ready: hint.is_none(),
                reason: hint.unwrap_or_default(),
                word: "flux".to_owned(),
                kind: RouteKind::Flux,
            });
        }
        routes
    }

    /// The entries FluxRouter lists as models of their own, by canonical model: FluxRouter names one
    /// `flux-pinned-gpt-6-2-astra` where the keys say `gpt-6.2-astra`, so the agent does not group them.
    /// Signed out, the bundled catalogue's entries (`gpt-5` for `flux-pinned-gpt-5`) are the FluxRouter
    /// models known without a network call.
    pub(crate) fn flux_index(&self) -> FluxIndex {
        let bundled = bundled_flux_models();
        let mut index = FluxIndex::new();
        let meta_of =
            |info: &acp::ModelInfo, key: &str| info.meta.as_ref().and_then(|m| m.get(key)).cloned();
        // Once Flux names the maker's model on some rows, a row without that name is a routed alias
        // (`flux-fast`) unless its id says which model it is.
        let catalog_names_upstream = self
            .available
            .values()
            .any(|info| meta_of(info, "upstream").is_some());
        for (id, info) in &self.available {
            let plain_flux = alt_route_of(info).is_none()
                && routes_of(info).is_empty()
                && route_label_of(info).is_none()
                && !info
                    .meta
                    .as_ref()
                    .is_some_and(|m| m.contains_key(OUTSIDE_CATALOG_META_KEY));
            // A row away from the configured API never takes another model's Flux slot.
            if !plain_flux || meta_of(info, "offOrigin").is_some() {
                continue;
            }
            let upstream = meta_of(info, "upstream")
                .and_then(|u| u.get("model")?.as_str().map(canonical_model));
            let bundled_model = bundled
                .iter()
                .find(|(bundled_id, _)| bundled_id == id.0.as_ref())
                .map(|(_, model)| model.clone());
            let model = match (upstream, bundled_model) {
                (Some(model), _) | (None, Some(model)) => model,
                (None, None) if id.0.starts_with("flux-pinned-") || !catalog_names_upstream => {
                    canonical_model(&id.0)
                }
                (None, None) => continue,
            };
            index.entry(model).or_insert_with(|| id.clone());
        }
        index
    }

    /// FluxRouter entries shown as a route on another model's row: flux entry -> that row.
    pub(crate) fn flux_hosts(&self) -> HashMap<acp::ModelId, acp::ModelId> {
        self.flux_hosts_with(&self.flux_index())
    }

    pub(crate) fn flux_hosts_with(&self, flux: &FluxIndex) -> HashMap<acp::ModelId, acp::ModelId> {
        let mut hosts = HashMap::new();
        for (id, info) in &self.available {
            if alt_route_of(info).is_some() || route_label_of(info).is_none() {
                continue;
            }
            let routes = self.routes_with(id, flux);
            if let Some(flux) = routes.last().filter(|r| r.kind == RouteKind::Flux) {
                hosts
                    .entry(acp::ModelId::new(flux.key.as_str()))
                    .or_insert_with(|| id.clone());
            }
        }
        hosts
    }

    /// The row `id` is shown on: its primary entry for an alternate route, the host row for a bundled
    /// FluxRouter entry shown as a route, else `id` itself.
    pub(crate) fn primary_of(&self, id: &acp::ModelId) -> acp::ModelId {
        if let Some(primary) = self.available.get(id).and_then(alt_route_of) {
            return acp::ModelId::new(primary);
        }
        self.flux_hosts().remove(id).unwrap_or_else(|| id.clone())
    }

    /// The name typed for the row `id`: its bare name when that resolves to the row itself
    /// (`exact`: to this very entry, as Enter needs; otherwise to any entry shown on the row, as the
    /// route step needs), else the entry's full name.
    pub(crate) fn row_name(&self, id: &acp::ModelId, exact: bool) -> String {
        let Some(info) = self.available.get(id) else {
            return id.0.to_string();
        };
        let bare = bare_name_of(info);
        let resolved = self.resolve_picker_name(bare);
        let ok = match resolved {
            Some(r) if exact => &r == id,
            Some(r) => &self.primary_of(&r) == id,
            None => false,
        };
        if ok {
            bare.to_owned()
        } else {
            info.name.clone()
        }
    }

    /// Every model some route reaches right now, once each, best route first, in list order.
    pub(crate) fn usable_models(&self) -> Vec<UsableModel> {
        self.available
            .iter()
            .filter(|(_, info)| alt_route_of(info).is_none() && connect_hint(info).is_none())
            .map(|(id, info)| UsableModel {
                id: id.clone(),
                name: info.name.clone(),
                badge: badge_of(info),
            })
            .collect()
    }

    /// Why the model named `explicit` (the user's own `[models] default`) cannot be used right now,
    /// as `(display name, what to connect)`. `None` when it is usable, unknown to the list, or when
    /// no other model is usable (the sign-in picker handles that case).
    pub(crate) fn unusable_default_reason(&self, explicit: &str) -> Option<(String, String)> {
        let id = self.resolve_by_name_or_id(explicit)?;
        let primary = self
            .available
            .get(&id)
            .and_then(alt_route_of)
            .map(acp::ModelId::new)
            .unwrap_or(id);
        let info = self.available.get(&primary)?;
        let why = connect_hint(info)?;
        if self.usable_models().is_empty() {
            return None;
        }
        Some((info.name.clone(), why))
    }

    /// One line for the welcome screen when Fuigo started on a route other than Flux Router: the model,
    /// the route, and how to change it. Nothing is routed silently.
    pub fn route_note(&self) -> Option<String> {
        let route = self
            .current_route_label()
            .filter(|r| r != FLUX_ROUTE_LABEL)?;
        let name = self.current_model_name()?;
        if route == "ChatGPT plan" {
            return Some(fuigo_shell::auth::subscription::PLAN_USAGE.into());
        }
        Some(format!("Using {name} \u{b7} {route}. /model changes it."))
    }

    /// Machine-readable model ID string for the current model (e.g. "grok-4.5").
    pub fn current_model_id_str(&self) -> Option<&str> {
        Some(self.current.as_ref()?.0.as_ref())
    }

    /// Whether the current model accepts image input, read from the model's `meta` (the ACP extension point, same source as `totalContextTokens`).
    /// Honors an explicit `acceptsImages` bool, else an `inputModalities` array containing `"image"`.
    /// DEFAULTS TO `true` when neither key is present: all current Fuigo models accept images, so nothing is suppressed today.
    /// Once the ACP server populates the key, non-vision models get suppressed.
    pub fn current_model_accepts_images(&self) -> bool {
        let Some(meta) = self
            .current
            .as_ref()
            .and_then(|id| self.available.get(id))
            .and_then(|info| info.meta.as_ref())
        else {
            return true;
        };
        if let Some(accepts) = meta.get("acceptsImages").and_then(|v| v.as_bool()) {
            return accepts;
        }
        if let Some(modalities) = meta.get("inputModalities").and_then(|v| v.as_array()) {
            return modalities
                .iter()
                .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("image")));
        }
        true
    }

    /// Returns the override, else the selection if the current model supports it, else the model default.
    pub fn get_context_window(&self) -> Option<u64> {
        if let Some(window) = self.context_window_override {
            return Some(window);
        }
        let id = self.current.as_ref()?;
        let default = self.model_default_window(id);
        match self.context_window_selection {
            Some(selection)
                if default == Some(selection)
                    || self.context_window_options_for(id).contains(&selection) =>
            {
                Some(selection)
            }
            _ => default,
        }
    }

    /// The window a switch to `id` uses without a pick: the selection if `id` lists it, else its default.
    pub(crate) fn window_after_switch_to(&self, id: &acp::ModelId) -> Option<u64> {
        self.context_window_selection
            .filter(|selection| self.context_window_options_for(id).contains(selection))
            .or_else(|| self.model_default_window(id))
    }

    /// The model's catalog default (`totalContextTokens`).
    pub(crate) fn model_default_window(&self, id: &acp::ModelId) -> Option<u64> {
        self.available
            .get(id)
            .and_then(|info| info.meta.as_ref())
            .and_then(|meta| meta.get("totalContextTokens"))
            .and_then(|value| value.as_u64())
    }

    /// The notice the current model carries in `meta.notice`, if any.
    /// It arrives over ACP from the agent, so it is scrubbed again here as untrusted text before it is held.
    pub fn current_notice(&self) -> Option<ModelNotice> {
        let info = self.available.get(self.current.as_ref()?)?;
        crate::views::model_notice_banner::sanitize(parse_model_notice_meta(info.meta.as_ref())?)
    }

    /// The selectable windows for the current model, empty when the catalog lists none.
    pub fn context_window_options(&self) -> Vec<u64> {
        match self.current.as_ref() {
            Some(id) => self.context_window_options_for(id),
            None => Vec::new(),
        }
    }

    pub(crate) fn context_window_options_for(&self, id: &acp::ModelId) -> Vec<u64> {
        self.available
            .get(id)
            .and_then(|info| parse_context_windows_meta(info.meta.as_ref()))
            .map(|windows| windows.into_iter().map(|w| w.get()).collect())
            .unwrap_or_default()
    }

    /// Used for subagent views where SubagentProgress reports an actual window that may differ from the inherited model's metadata.
    pub fn override_context_window(&mut self, tokens: u64) {
        self.context_window_override = Some(tokens);
    }

    /// Replace the available-model list.
    /// Leaves `current` and `reasoning_effort` alone; those change only via `/model`, create, or load.
    pub fn update_catalog(&mut self, new_available: IndexMap<acp::ModelId, acp::ModelInfo>) {
        self.available = new_available;
    }

    /// Set the current model and resolve reasoning effort from catalog meta.
    pub fn set_current(
        &mut self,
        model_id: acp::ModelId,
        effort_override: Option<ReasoningEffort>,
    ) {
        self.current = Some(model_id.clone());
        self.reasoning_effort = effort_override.or_else(|| {
            self.available
                .get(&model_id)
                .and_then(|info| parse_reasoning_effort_meta(info.meta.as_ref()))
        });
    }

    /// The reasoning-effort menu for the current model. An unset or unsupported model yields no menu.
    /// A supported model uses the server list when present, else the built-in fallback.
    pub fn reasoning_effort_options(&self) -> Vec<ReasoningEffortOption> {
        match self.current.as_ref() {
            Some(id) => self.reasoning_effort_options_for(id),
            None => Vec::new(),
        }
    }

    /// Menu for a specific catalog model id (used by `/model`'s effort phase).
    /// `parse_reasoning_efforts_meta` returns `None` when the list is absent, not an array, or present but unusable.
    /// All of those fall back to the built-in menu, exactly as the shell's session picker does.
    pub(crate) fn reasoning_effort_options_for(
        &self,
        id: &acp::ModelId,
    ) -> Vec<ReasoningEffortOption> {
        let Some(info) = self.available.get(id) else {
            return Vec::new();
        };
        if !supports_reasoning_effort_meta(info.meta.as_ref()) {
            return Vec::new();
        }
        parse_reasoning_efforts_meta(info.meta.as_ref()).unwrap_or_else(legacy_effort_options)
    }

    /// Map a typed or selected effort token to its canonical value for the current model.
    /// Accepts a menu option id (case-insensitive) or a canonical level that appears as a value in that model's menu.
    /// Levels the model does not offer (e.g. `none` on grok-4.5) are rejected so the TUI fails instead of sending a blocked effort to the API.
    pub fn resolve_effort_token(&self, token: &str) -> Option<ReasoningEffort> {
        match self.current.as_ref() {
            Some(id) => self.resolve_effort_token_for(id, token),
            // No model yet: still parse so the deferred CLI switch can hold a token
            // It is re-validated with `resolve_effort_for_model` once a model is active
            None => token.parse::<ReasoningEffort>().ok(),
        }
    }

    /// [`Self::resolve_effort_token`] scoped to a specific catalog model id.
    pub(crate) fn resolve_effort_token_for(
        &self,
        id: &acp::ModelId,
        token: &str,
    ) -> Option<ReasoningEffort> {
        let options = self.reasoning_effort_options_for(id);
        if let Some(option) = options
            .iter()
            .find(|opt| opt.id.eq_ignore_ascii_case(token))
        {
            return Some(option.value);
        }
        let parsed = token.parse::<ReasoningEffort>().ok()?;
        options
            .iter()
            .find(|opt| opt.value == parsed)
            .map(|o| o.value)
    }

    /// Gate on the model's support flag first, then resolve the token (menu id or canonical level).
    /// This one decision is shared by `/effort`, the CLI deferred switch, and headless.
    /// Each caller only maps the [`EffortTokenError`] to its own error message.
    pub(crate) fn resolve_effort_for_model(
        &self,
        id: &acp::ModelId,
        token: &str,
    ) -> Result<ReasoningEffort, EffortTokenError> {
        let supports = self
            .available
            .get(id)
            .map(|info| supports_reasoning_effort_meta(info.meta.as_ref()))
            .unwrap_or(false);
        if !supports {
            return Err(EffortTokenError::Unsupported);
        }
        self.resolve_effort_token_for(id, token)
            .ok_or_else(|| EffortTokenError::UnknownToken {
                token: token.to_string(),
                // The offered list holds menu option ids only, matching `/effort` autocomplete
                // It never invents levels (none/minimal/…) the model does not offer
                offered: self
                    .reasoning_effort_options_for(id)
                    .into_iter()
                    .map(|opt| opt.id)
                    .collect(),
            })
    }

    /// Resolve a user-supplied name to a `ModelId` via case-insensitive ASCII match against the catalog.
    pub fn resolve_by_name_or_id(&self, query: &str) -> Option<acp::ModelId> {
        self.available.iter().find_map(|(id, info)| {
            if info.name.eq_ignore_ascii_case(query) || id.0.as_ref().eq_ignore_ascii_case(query) {
                Some(id.clone())
            } else {
                None
            }
        })
    }

    /// What `/model` accepts: an exact name or id first, then the bare name a `/model` row shows
    /// ("gpt-6.2-astra" for "gpt-6.2-astra (ChatGPT subscription)"), on primary entries only. Other
    /// callers (headless, settings, the startup default) keep the exact match.
    pub(crate) fn resolve_picker_name(&self, query: &str) -> Option<acp::ModelId> {
        self.resolve_by_name_or_id(query).or_else(|| {
            self.available.iter().find_map(|(id, info)| {
                (alt_route_of(info).is_none() && bare_name_of(info).eq_ignore_ascii_case(query))
                    .then(|| id.clone())
            })
        })
    }

    pub fn display_name_for(&self, id: &acp::ModelId) -> String {
        self.available
            .get(id)
            .map(|info| info.name.clone())
            .unwrap_or_else(|| id.0.to_string())
    }

    /// Cycle to the next model.
    pub fn next_model(&self) -> Option<acp::ModelId> {
        if self.available.is_empty() {
            None
        } else if let Some(ref current) = self.current {
            let idx = self.available.get_index_of(current)?;
            let idx = (idx + 1) % self.available.len();
            Some(self.available.get_index(idx)?.0.clone())
        } else {
            Some(self.available.first()?.0.clone())
        }
    }
}

impl From<Option<acp::SessionModelState>> for ModelState {
    fn from(state: Option<acp::SessionModelState>) -> Self {
        state
            .map(|state| {
                let mut models = IndexMap::new();
                for model in state.available_models {
                    models.insert(model.model_id.clone(), model);
                }
                let current_model = models
                    .contains_key(&state.current_model_id)
                    .then_some(state.current_model_id);
                let reasoning_effort = current_model
                    .as_ref()
                    .and_then(|id| models.get(id))
                    .and_then(|info| parse_reasoning_effort_meta(info.meta.as_ref()));
                let context_window_selection = current_model
                    .as_ref()
                    .and_then(|id| models.get(id))
                    .and_then(|info| parse_context_window_meta(info.meta.as_ref()))
                    .map(std::num::NonZeroU64::get);
                Self {
                    available: models,
                    current: current_model,
                    reasoning_effort,
                    context_window_override: None,
                    context_window_selection,
                    model_changed_during_switch: false,
                }
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn sample_models() -> ModelState {
        let mut state = ModelState::default();
        let id_a = acp::ModelId::new(Arc::from("model-a"));
        let id_b = acp::ModelId::new(Arc::from("model-b"));
        state.available.insert(
            id_a.clone(),
            acp::ModelInfo::new(id_a.clone(), "Model A".to_string()),
        );
        state.available.insert(
            id_b.clone(),
            acp::ModelInfo::new(id_b.clone(), "Model B".to_string()),
        );
        state.current = Some(id_a);
        state
    }

    #[test]
    fn test_current_model_name() {
        let state = sample_models();
        assert_eq!(state.current_model_name(), Some("Model A".to_string()));
    }

    #[test]
    fn test_next_model_cycles() {
        let state = sample_models();
        let next = state.next_model().unwrap();
        assert_eq!(next.0.as_ref(), "model-b");
    }

    #[test]
    fn test_next_model_wraps() {
        let mut state = sample_models();
        state.current = Some(acp::ModelId::new(Arc::from("model-b")));
        let next = state.next_model().unwrap();
        assert_eq!(next.0.as_ref(), "model-a");
    }

    #[test]
    fn test_empty_state() {
        let state = ModelState::default();
        assert!(state.is_empty());
        assert!(state.current_model_name().is_none());
        assert!(state.next_model().is_none());
    }

    fn state_with_meta(meta: Option<serde_json::Value>) -> ModelState {
        let id = acp::ModelId::new(Arc::from("m"));
        let mut state = ModelState::default();
        state.available.insert(
            id.clone(),
            acp::ModelInfo::new(id.clone(), "M".to_string())
                .meta(meta.and_then(|v| v.as_object().cloned())),
        );
        state.current = Some(id);
        state
    }

    #[test]
    fn accepts_images_defaults_true_when_meta_absent() {
        // No current model, empty meta, and a meta without the key all default to `true`; a no-op until the server populates the key
        assert!(ModelState::default().current_model_accepts_images());
        assert!(state_with_meta(None).current_model_accepts_images());
        assert!(
            state_with_meta(Some(serde_json::json!({ "totalContextTokens": 256000 })))
                .current_model_accepts_images()
        );
    }

    #[test]
    fn reasoning_effort_options_renders_server_list() {
        let state = state_with_meta(Some(serde_json::json!({
            "supportsReasoningEffort": true,
            "reasoningEfforts": [
                { "id": "balanced", "value": "medium", "label": "Balanced" },
                { "id": "deep", "value": "xhigh", "label": "Deep", "description": "Max" },
            ],
        })));
        let opts = state.reasoning_effort_options();
        assert_eq!(opts.len(), 2);
        assert_eq!(opts[0].label, "Balanced");
        assert_eq!(opts[0].value, ReasoningEffort::Medium);
        assert_eq!(opts[1].id, "deep");
        assert_eq!(opts[1].description.as_deref(), Some("Max"));
    }

    #[test]
    fn reasoning_effort_options_gate_first_empty_when_unsupported() {
        // A default state has no current model, so no menu
        assert!(ModelState::default().reasoning_effort_options().is_empty());
        // A model that does not support effort gets no menu, even with a list present
        let state = state_with_meta(Some(serde_json::json!({
            "reasoningEfforts": [{ "value": "high" }],
        })));
        assert!(state.reasoning_effort_options().is_empty());
    }

    #[test]
    fn reasoning_effort_options_falls_back_to_builtin_menu() {
        // Supported but no server list falls back to today's four-row built-in menu
        let state = state_with_meta(Some(serde_json::json!({
            "supportsReasoningEffort": true,
        })));
        let ids: Vec<_> = state
            .reasoning_effort_options()
            .into_iter()
            .map(|o| o.id)
            .collect();
        assert_eq!(ids, ["xhigh", "high", "medium", "low"]);
    }

    #[test]
    fn reasoning_effort_options_falls_back_when_list_present_but_unusable() {
        // An explicit empty list, and a list whose every entry was skipped as invalid under version skew, both fall back to the built-in menu
        // Falling back rather than silently vanishing matches the shell picker
        for meta in [
            serde_json::json!({ "supportsReasoningEffort": true, "reasoningEfforts": [] }),
            serde_json::json!({
                "supportsReasoningEffort": true,
                "reasoningEfforts": [{ "value": "quantum" }],
            }),
        ] {
            let ids: Vec<_> = state_with_meta(Some(meta.clone()))
                .reasoning_effort_options()
                .into_iter()
                .map(|o| o.id)
                .collect();
            assert_eq!(ids, ["xhigh", "high", "medium", "low"], "for meta {meta}");
        }
    }

    #[test]
    fn resolve_effort_token_maps_remap_id_to_canonical_value() {
        let state = state_with_meta(Some(serde_json::json!({
            "supportsReasoningEffort": true,
            "reasoningEfforts": [
                { "id": "deep", "value": "xhigh", "label": "Deep" },
                { "id": "high", "value": "high", "label": "High" },
            ],
        })));
        // The typed id resolves to its canonical wire value
        assert_eq!(
            state.resolve_effort_token("deep"),
            Some(ReasoningEffort::Xhigh)
        );
        assert_eq!(
            state.resolve_effort_token("DEEP"),
            Some(ReasoningEffort::Xhigh)
        );
        // Canonical level offered by the menu is accepted by value.
        assert_eq!(
            state.resolve_effort_token("high"),
            Some(ReasoningEffort::High)
        );
        // Levels the model does not offer (none/minimal on 4.5-style menus) are rejected; better than a server-side 400
        assert!(state.resolve_effort_token("minimal").is_none());
        assert!(state.resolve_effort_token("none").is_none());
        assert!(state.resolve_effort_token("bogus").is_none());
    }

    #[test]
    fn resolve_effort_token_accepts_none_only_when_menu_offers_it() {
        let with_none = state_with_meta(Some(serde_json::json!({
            "supportsReasoningEffort": true,
            "reasoningEfforts": [
                { "value": "none", "label": "None", "default": true },
                { "value": "high", "label": "High" },
            ],
        })));
        assert_eq!(
            with_none.resolve_effort_token("none"),
            Some(ReasoningEffort::None)
        );

        let without_none = state_with_meta(Some(serde_json::json!({
            "supportsReasoningEffort": true,
            "reasoningEfforts": [
                { "value": "high", "label": "High", "default": true },
                { "value": "low", "label": "Low" },
            ],
        })));
        assert!(without_none.resolve_effort_token("none").is_none());
        let err = without_none
            .resolve_effort_for_model(without_none.current.as_ref().unwrap(), "none")
            .unwrap_err();
        assert_eq!(
            err,
            EffortTokenError::UnknownToken {
                token: "none".to_string(),
                offered: vec!["high".to_string(), "low".to_string()],
            }
        );
        // The error copy must list only this model's options, never a hardcoded none/minimal/…
        // The rejected token may still appear quoted in "unknown effort level '…'"
        let msg = err.message();
        assert!(msg.contains("use one of: high, low"), "msg={msg}");
        let offered_half = msg
            .split_once("; ")
            .map(|(_, rest)| rest)
            .expect("message should have '; ' separator");
        assert!(
            !offered_half.contains("none"),
            "must not advertise blocked level: {msg}"
        );
        assert!(
            !offered_half.contains("minimal"),
            "must not advertise blocked level: {msg}"
        );
        assert!(
            !msg.contains("unset"),
            "unset is log-only, not a user token: {msg}"
        );
    }

    #[test]
    fn resolve_effort_token_legacy_menu_rejects_none() {
        // supportsReasoningEffort without a server list means the built-in low..xhigh menu
        let state = state_with_meta(Some(serde_json::json!({
            "supportsReasoningEffort": true,
        })));
        assert!(state.resolve_effort_token("none").is_none());
        assert!(state.resolve_effort_token("minimal").is_none());
        assert_eq!(
            state.resolve_effort_token("low"),
            Some(ReasoningEffort::Low)
        );
    }

    #[test]
    fn accepts_images_honors_explicit_meta() {
        assert!(
            !state_with_meta(Some(serde_json::json!({ "acceptsImages": false })))
                .current_model_accepts_images()
        );
        assert!(
            state_with_meta(Some(serde_json::json!({ "acceptsImages": true })))
                .current_model_accepts_images()
        );
        // inputModalities array form.
        assert!(
            state_with_meta(Some(
                serde_json::json!({ "inputModalities": ["text", "image"] })
            ))
            .current_model_accepts_images()
        );
        assert!(
            !state_with_meta(Some(serde_json::json!({ "inputModalities": ["text"] })))
                .current_model_accepts_images()
        );
    }

    fn windowed_state() -> ModelState {
        let mut state = state_with_meta(Some(serde_json::json!({
            "totalContextTokens": 100_000,
            "contextWindows": [100_000, 400_000],
        })));
        state.current = state.available.keys().next().cloned();
        state
    }

    #[test]
    fn context_window_defaults_to_the_model_and_follows_a_listed_selection() {
        let mut state = windowed_state();
        assert_eq!(state.context_window_options(), vec![100_000, 400_000]);
        assert_eq!(state.get_context_window(), Some(100_000));
        state.context_window_selection = Some(400_000);
        assert_eq!(state.get_context_window(), Some(400_000));
        // A selection the model does not list is not shown
        state.context_window_selection = Some(250_000);
        assert_eq!(state.get_context_window(), Some(100_000));
        // The subagent override still wins
        state.context_window_selection = Some(400_000);
        state.override_context_window(77_000);
        assert_eq!(state.get_context_window(), Some(77_000));
    }

    #[test]
    fn window_after_switch_keeps_a_selection_only_when_the_target_lists_it() {
        let mut state = windowed_state();
        let a = state.current.clone().unwrap();
        let other = acp::ModelId::new(Arc::from("other"));
        let mut info = acp::ModelInfo::new(other.clone(), "Other".to_string());
        info.meta = serde_json::json!({
            "totalContextTokens": 128_000,
            "contextWindows": [128_000, 400_000],
        })
        .as_object()
        .cloned();
        state.available.insert(other.clone(), info);
        let plain = acp::ModelId::new(Arc::from("plain"));
        let mut info = acp::ModelInfo::new(plain.clone(), "Plain".to_string());
        info.meta = serde_json::json!({ "totalContextTokens": 64_000 })
            .as_object()
            .cloned();
        state.available.insert(plain.clone(), info);

        state.context_window_selection = Some(400_000);
        assert_eq!(state.window_after_switch_to(&a), Some(400_000));
        assert_eq!(state.window_after_switch_to(&other), Some(400_000));
        assert_eq!(state.window_after_switch_to(&plain), Some(64_000));
    }

    #[test]
    fn selection_comes_from_the_current_models_meta_on_load() {
        let id = acp::ModelId::new(Arc::from("m"));
        let mut info = acp::ModelInfo::new(id.clone(), "M".to_string());
        info.meta = serde_json::json!({
            "totalContextTokens": 100_000,
            "contextWindows": [100_000, 400_000],
            "contextWindow": 400_000,
        })
        .as_object()
        .cloned();
        let state: ModelState = Some(acp::SessionModelState::new(id, vec![info])).into();
        assert_eq!(state.context_window_selection, Some(400_000));
        assert_eq!(state.get_context_window(), Some(400_000));
    }

    // ---- the route is part of "which model am I on" ----

    fn with_route(id: &str, label: &str) -> ModelState {
        let mut meta = serde_json::Map::new();
        meta.insert(
            fuigo_shell::agent::config::ROUTE_META_KEY.to_owned(),
            serde_json::json!({ "label": label }),
        );
        let id = acp::ModelId::new(Arc::from(id));
        let mut state = ModelState::default();
        state.available.insert(
            id.clone(),
            acp::ModelInfo::new(id.clone(), "Grok 4.7").meta(Some(meta)),
        );
        state.current = Some(id);
        state
    }

    #[test]
    fn the_current_route_comes_from_the_models_meta() {
        let state = with_route("xai/grok-4.7", "Grok subscription");
        assert_eq!(state.current_model_name().as_deref(), Some("Grok 4.7"));
        assert_eq!(
            state.current_route_label().as_deref(),
            Some("Grok subscription")
        );
    }

    #[test]
    fn the_route_note_names_model_and_route_unless_the_route_is_flux() {
        let note = with_route("xai/grok-4.7", "Grok subscription")
            .route_note()
            .expect("a note");
        assert_eq!(
            note,
            "Using Grok 4.7 \u{b7} Grok subscription. /model changes it."
        );
        assert_eq!(with_route("grok-4.7", "Flux Router").route_note(), None);
        assert_eq!(ModelState::default().route_note(), None);
    }

    /// Flux Router is the unmarked route on the wire, so a listed model with no route in its `meta` is on Flux
    /// Router and the status line says so ("Never route silently"). A model the list does not know gets no
    /// invented route (see `model_changed_outside_the_catalog_without_a_route_invents_none`).
    #[test]
    fn a_listed_model_with_no_route_is_on_flux_router() {
        let mut state = ModelState::default();
        let id = acp::ModelId::new(Arc::from("m"));
        state
            .available
            .insert(id.clone(), acp::ModelInfo::new(id.clone(), "M"));
        state.current = Some(id);
        assert_eq!(state.current_route_label().as_deref(), Some("Flux Router"));
        assert_eq!(
            state.route_note(),
            None,
            "Flux Router is the default: no note"
        );
        state.current = Some(acp::ModelId::new(Arc::from("not-listed")));
        assert_eq!(state.current_route_label(), None);
    }

    fn catalog(rows: &[(&str, serde_json::Value)]) -> ModelState {
        let mut state = ModelState::default();
        for (id, meta) in rows {
            let model = acp::ModelId::new(Arc::from(*id));
            state.available.insert(
                model.clone(),
                acp::ModelInfo::new(model, (*id).to_string()).meta(meta.as_object().cloned()),
            );
        }
        state
    }

    fn joined(state: &ModelState, model: &str) -> Option<String> {
        state
            .flux_index()
            .get(&canonical_model(model))
            .map(|id| id.0.to_string())
    }

    /// The shipped path while Flux names no upstream models: exactly today's name rule.
    #[test]
    fn a_catalog_without_upstream_names_joins_as_today() {
        let state = catalog(&[
            ("flux-pinned-gpt-6-2-astra", serde_json::json!({})),
            ("flux-fast", serde_json::json!({})),
            ("gpt-5", serde_json::json!({})),
        ]);
        assert_eq!(
            joined(&state, "flux-pinned-gpt-6-2-astra").as_deref(),
            Some("flux-pinned-gpt-6-2-astra")
        );
        assert_eq!(joined(&state, "flux-fast").as_deref(), Some("flux-fast"));
        // A bundled row joins under the pinned model it names.
        assert_eq!(
            joined(&state, "flux-pinned-gpt-5").as_deref(),
            Some("gpt-5")
        );
    }

    #[test]
    fn an_upstream_name_joins_and_routed_aliases_do_not() {
        let state = catalog(&[
            (
                "flux-pinned-x",
                serde_json::json!({"upstream": {"model": "gpt-6.2-astra", "provider": "openai"}}),
            ),
            ("flux-pinned-claude-opus-5", serde_json::json!({})),
            ("flux-fast", serde_json::json!({})),
            ("gpt-5", serde_json::json!({})),
        ]);
        assert_eq!(
            joined(&state, "gpt-6.2-astra").as_deref(),
            Some("flux-pinned-x")
        );
        assert_eq!(
            joined(&state, "flux-pinned-claude-opus-5").as_deref(),
            Some("flux-pinned-claude-opus-5"),
            "a pinned row without the field still joins"
        );
        assert_eq!(
            joined(&state, "flux-pinned-gpt-5").as_deref(),
            Some("gpt-5"),
            "bundled still joins"
        );
        assert!(
            !state
                .flux_index()
                .values()
                .any(|id| id.0.as_ref() == "flux-fast"),
            "a routed alias joins nothing once upstream names exist"
        );
    }

    #[test]
    fn an_off_origin_row_never_takes_the_flux_slot() {
        let state = catalog(&[
            (
                "flux-pinned-gpt-6-2-astra",
                serde_json::json!({"offOrigin": true}),
            ),
            (
                "gpt-6.2-astra-elsewhere",
                serde_json::json!({"offOrigin": true}),
            ),
        ]);
        assert!(state.flux_index().is_empty(), "{:?}", state.flux_index());
    }
}
