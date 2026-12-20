//! `/model` (alias `/m`): switch the model and optionally its reasoning effort.
//! Chained autocomplete: after picking a reasoning-supported model, the trailing space re-opens the dropdown into a `low|medium|high|xhigh` sub-menu.

use agent_client_protocol as acp;
use fuigo_shell::sampling::types::supports_reasoning_effort_meta;

use crate::acp::model_state::{FLUX_SIGNED_OUT, ModelState, RouteKind, RouteMeta};
use crate::app::actions::Action;
use crate::slash::command::{
    AppCtx, ArgItem, CommandExecCtx, CommandResult, SlashCommand, slash_meta,
};
use crate::slash::commands::effort_levels::build_effort_arg_items;

pub(crate) fn suggesting_models(prompt: &crate::views::prompt_widget::PromptWidget) -> bool {
    // An empty catalog or a filter with no matches still needs the upcoming broadcast.
    let mut active = false;
    prompt.slash_state.update(|s| {
        active = s.command_recognized
            && s.args_range.is_some()
            && matches!(s.query.as_str(), "model" | "m");
    });
    active
}

pub(crate) fn refresh_picker(agent: &mut crate::app::agent_view::AgentView) {
    let models = &agent.session.models;
    if suggesting_models(&agent.prompt) {
        agent.prompt.refresh_slash(models);
    }
    let Some(crate::views::modal::ActiveModal::ArgPicker {
        command,
        args_query,
        items,
        original_items,
        state,
        ..
    }) = &mut agent.active_modal
    else {
        return;
    };
    if !matches!(command.as_str(), "model" | "m") {
        return;
    }
    let selected = items
        .get(state.selected)
        .map(|item| item.insert_text.clone());
    let ctx = agent.prompt.slash_controller.app_ctx(models);
    *original_items = ModelCommand
        .suggest_args(&ctx, args_query)
        .unwrap_or_default();
    let q = state.query().to_lowercase();
    *items = original_items
        .iter()
        .filter(|item| {
            q.is_empty()
                || [&item.match_text, &item.display, &item.description]
                    .iter()
                    .any(|text| text.to_lowercase().contains(&q))
        })
        .cloned()
        .collect();
    state.selected = items
        .iter()
        .position(|item| Some(&item.insert_text) == selected.as_ref())
        .unwrap_or_else(|| state.selected.min(items.len().saturating_sub(1)));
}

/// Switch the active model (and optionally its reasoning effort).
pub struct ModelCommand;

impl SlashCommand for ModelCommand {
    slash_meta! {
        name: "model",
        aliases: ["m"],
        description: "Switch the active model",
        usage: "/model <name> [effort]",
        takes_args: true,
        args_required: true,
        session_scoped: true,
        // The dashboard offers `/model` to pick the model for the next spawned agent (intercepted in `dispatch_dashboard_dispatch_slash`).
        offered_when_session_less: true,
        arg_placeholder: "<model> [effort]",
    }

    fn suggest_args(&self, ctx: &AppCtx, args_query: &str) -> Option<Vec<ArgItem>> {
        if ctx.models.is_empty() {
            return None;
        }

        // Route phase: "<model> via " lists the other ways of reaching that model.
        if let Some(items) = build_route_items(ctx.models, args_query) {
            return Some(items);
        }

        // Effort phase if input is "<reasoning-model> ", else model phase.
        if let Some(model_id) = detect_effort_phase(ctx.models, args_query) {
            return Some(build_effort_items(ctx.models, &model_id));
        }
        Some(build_model_items(ctx.models))
    }

    fn run(&self, ctx: &mut CommandExecCtx, args: &str) -> CommandResult {
        let trimmed = args.trim();
        if trimmed.is_empty() {
            return CommandResult::Error("Usage: /model <name> [effort]".into());
        }

        // "<model> via <route>": pick a route other than the one Fuigo ranked first.
        if let Some((name, word)) = trimmed.rsplit_once(" via ") {
            return match ctx.models.resolve_route(name.trim(), word) {
                // Nothing to switch to until the user signs in: say how, and stay on the current model.
                Ok(route) if route.kind == RouteKind::Flux && !route.ready => {
                    CommandResult::Message(format!(
                        "{FLUX_SIGNED_OUT}, then choose FluxRouter for {} again.",
                        name.trim()
                    ))
                }
                Ok(route) => {
                    CommandResult::Action(Action::SetDefaultModel(acp::ModelId::new(route.key)))
                }
                Err(words) if words.is_empty() => {
                    CommandResult::Error(format!("Unknown model: {}", name.trim()))
                }
                Err(words) => CommandResult::Error(format!(
                    "{} has no `{}` route. Routes: {}",
                    name.trim(),
                    word.trim(),
                    words.join(", ")
                )),
            };
        }

        // Prefer an exact full-string catalog match first. Model display names often contain spaces ("Grok 4.5").
        // If we split on the last token first, a shorter catalog entry ("Fuigo") would steal the prefix and treat "4.5" as an effort level
        if let Some(id) = ctx.models.resolve_picker_name(trimmed) {
            return CommandResult::Action(Action::SetDefaultModel(id));
        }

        // A trailing effort token on a reasoning model makes a session-scoped switch (not persisted as default)
        // Resolve via the shared gate so a rejected level (e.g. `none` on grok-4.5) reports the effort error with the model's offered ids.
        // Without it the fall-through reports "Unknown model: … none"
        if let Some((prefix, token)) = split_trailing_token(trimmed)
            && let Some(id) = resolve_model(ctx.models, prefix)
            && ctx
                .models
                .available
                .get(&id)
                .map(supports_reasoning_effort)
                .unwrap_or(false)
        {
            return match ctx.models.resolve_effort_for_model(&id, token) {
                Ok(effort) => CommandResult::Action(Action::SwitchModel {
                    model_id: id,
                    effort: Some(effort),
                }),
                Err(err) => CommandResult::Error(err.message()),
            };
        }

        CommandResult::Error(format!("Unknown model: {trimmed}"))
    }
}

/// Look up a model by case-insensitive display name OR model id match.
fn resolve_model(models: &ModelState, name: &str) -> Option<acp::ModelId> {
    models.resolve_picker_name(name)
}

fn supports_reasoning_effort(info: &acp::ModelInfo) -> bool {
    supports_reasoning_effort_meta(info.meta.as_ref())
}

/// Split `args` into `(prefix, last_token)` on the final whitespace run.
/// Returns `None` when there is no interior whitespace to split on.
/// The token is resolved to an effort against the picked model's options by the caller.
fn split_trailing_token(args: &str) -> Option<(&str, &str)> {
    let (prefix, last) = args.rsplit_once(char::is_whitespace)?;
    let prefix = prefix.trim_end();
    if prefix.is_empty() || last.is_empty() {
        return None;
    }
    Some((prefix, last))
}

/// Returns the matched model id when `args_query` is `"<reasoning-model> ..."`.
/// Candidates are tried longest name first to disambiguate names that share a prefix.
fn detect_effort_phase(models: &ModelState, args_query: &str) -> Option<acp::ModelId> {
    // A row inserts its bare name ("gpt-6.2-astra "), so that is a candidate too.
    let mut candidates: Vec<(&acp::ModelId, &str)> = models
        .available
        .iter()
        .filter(|(_, info)| supports_reasoning_effort(info))
        .flat_map(|(id, info)| {
            let primary = crate::acp::model_state::alt_route_of(info).is_none();
            std::iter::once((id, info.name.as_str()))
                .chain(primary.then(|| (id, crate::acp::model_state::bare_name_of(info))))
        })
        .collect();
    candidates.sort_by_key(|(_, name)| std::cmp::Reverse(name.len()));

    for (id, name) in candidates {
        if args_query.len() > name.len()
            && args_query.is_char_boundary(name.len())
            && args_query[..name.len()].eq_ignore_ascii_case(name)
            && args_query[name.len()..].starts_with(char::is_whitespace)
        {
            return Some(id.clone());
        }
    }
    None
}

/// Widest route line on a model row: what fits beside a model name in the picker at 80 columns.
const ROUTE_LINE_BUDGET: usize = 46;
/// After the routes of a model that has more than one: Right or Tab opens them. The short form
/// stands in when the long one does not fit.
const MORE_ROUTES_HINT: &str = "  \u{2192} more";
const MORE_ROUTES_ARROW: &str = " \u{2192}";

/// A model's routes on its row, the one in use marked (the current model's route, else the one Enter
/// uses), abbreviated only as far as it takes to fit.
fn route_line(routes: &[RouteMeta], current: Option<&acp::ModelId>) -> String {
    use unicode_width::UnicodeWidthStr;
    let check = crate::glyphs::check_mark();
    let marked = routes
        .iter()
        .position(|r| current.is_some_and(|c| c.0.as_ref() == r.key))
        .unwrap_or(0);
    let mut line = String::new();
    // Shorter names first, then the shorter hint; the hint goes last, so every route name stays.
    let steps = [
        (0, MORE_ROUTES_HINT),
        (1, MORE_ROUTES_HINT),
        (2, MORE_ROUTES_HINT),
        (3, MORE_ROUTES_HINT),
        (3, MORE_ROUTES_ARROW),
        (4, MORE_ROUTES_ARROW),
        (5, MORE_ROUTES_ARROW),
        (5, ""),
    ];
    for (level, hint) in steps {
        let names: Vec<String> = routes
            .iter()
            .enumerate()
            .map(|(i, r)| {
                if i == marked {
                    format!("{} {check}", r.short_name(level))
                } else {
                    r.short_name(level)
                }
            })
            .collect();
        line = format!("{}{hint}", names.join(" \u{b7} "));
        if line.width() <= ROUTE_LINE_BUDGET {
            break;
        }
    }
    line
}

/// One row per logical model, named by the model alone.
/// A model reachable more than one way is ONE row listing every route, the one Enter uses marked
/// ("Subscription ✓ · OpenAI key · OpenRouter"); Right or Tab opens them (see [`build_route_items`]).
/// A model with one route names it. A model no route reaches is listed after the ones that work,
/// saying what to connect. Typing a route word (`key`, `openai`, `flux`) finds the models it reaches.
/// Reasoning models get a trailing space in `insert_text` so the prompt widget chains into the effort sub-menu.
fn build_model_items(models: &ModelState) -> Vec<ArgItem> {
    use crate::acp::model_state::{alt_route_of, bare_name_of, connect_hint};
    let flux = models.flux_index();
    let hosts = models.flux_hosts_with(&flux);
    let current =
        models
            .current
            .as_ref()
            .map(|c| match models.available.get(c).and_then(alt_route_of) {
                Some(primary) => acp::ModelId::new(primary),
                None => hosts.get(c).cloned().unwrap_or_else(|| c.clone()),
            });
    let mut items: Vec<ArgItem> = Vec::with_capacity(models.available.len());
    for (id, info) in &models.available {
        // An alternate route to a model already listed, or a FluxRouter entry shown on another row.
        if alt_route_of(info).is_some() || hosts.contains_key(id) {
            continue;
        }
        let routes = models.routes_with(id, &flux);
        let bare = bare_name_of(info);
        let mut display = bare.to_owned();
        if current.as_ref() == Some(id) {
            display.push_str(" (current)");
        }

        // A trailing space on reasoning models signals "more input expected" to the prompt widget
        // Enter then advances to the effort phase instead of submitting
        let name = models.row_name(id, true);
        let insert_text = if supports_reasoning_effort(info) {
            format!("{name} ")
        } else {
            name
        };

        let description = match connect_hint(info) {
            Some(hint) if !routes.iter().any(|r| r.ready) => format!("connect: {hint}"),
            _ if routes.len() > 1 => route_line(&routes, models.current.as_ref()),
            _ => {
                let route = routes.first().map(|r| r.short_name(0)).unwrap_or_default();
                match info.description.as_deref() {
                    Some(d) if !d.is_empty() => format!("{route} \u{b7} {d}"),
                    _ => route,
                }
            }
        };

        let route_words: Vec<String> = routes
            .iter()
            .map(|r| format!("{} {}", r.short_name(0), r.word))
            .collect();
        items.push(ArgItem {
            display,
            match_text: format!("{bare} {}", route_words.join(" ")),
            insert_text,
            description,
        });
    }
    items
}

/// `"<model> via "` lists that model's routes, best first, each saying what using it means.
/// `None` when `args_query` is not in the route phase or the model has a single route.
fn build_route_items(models: &ModelState, args_query: &str) -> Option<Vec<ArgItem>> {
    let (name, rest) = args_query.rsplit_once(" via")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let id = models.resolve_picker_name(name.trim())?;
    let routes = models.routes_for(&models.primary_of(&id));
    if routes.len() < 2 {
        return None;
    }
    Some(
        routes
            .into_iter()
            .map(|r| {
                let display = r.choice_text();
                // The reason's detail (a price) where it adds to the row; never a repeat of it.
                let detail = r.reason.split_once(": ").map_or("", |(_, d)| d);
                let description = if r.ready && !display.contains(detail) {
                    detail.to_owned()
                } else {
                    String::new()
                };
                ArgItem {
                    display,
                    // Ranked against the whole typed text (`Grok 4.7 via g`), so the route word alone would never match.
                    match_text: format!("{} via {}", name.trim(), r.word),
                    insert_text: format!("{} via {}", name.trim(), r.word),
                    description,
                }
            })
            .collect(),
    )
}

/// The route rows for the row whose typed name is `model_name`, as the `/model` picker opens them on
/// Right or Tab, with the `<model> via ` text that lists them. `None` when the model has a single route.
pub(crate) fn route_items_for(
    models: &ModelState,
    model_name: &str,
) -> Option<(String, Vec<ArgItem>)> {
    let id = models.resolve_picker_name(model_name.trim())?;
    let query = format!("{} via ", models.row_name(&models.primary_of(&id), false));
    Some((query.clone(), build_route_items(models, &query)?))
}

/// Whether a route-step row is a route the user cannot use yet (drawn dimmed).
pub(crate) fn is_unavailable_route(item: &ArgItem) -> bool {
    item.display == FLUX_SIGNED_OUT
}

/// One row per effort level for the `/model` chained effort phase.
/// `insert_text` is `"ModelName high"` so selecting a row completes both tokens.
fn build_effort_items(models: &ModelState, model_id: &acp::ModelId) -> Vec<ArgItem> {
    if !models.available.contains_key(model_id) {
        return Vec::new();
    }
    let model_name = models.row_name(model_id, true);
    let is_current_model = models.current.as_ref() == Some(model_id);
    let options = models.reasoning_effort_options_for(model_id);
    build_effort_arg_items(
        &options,
        models.reasoning_effort,
        is_current_model,
        |option| format!("{model_name} {}", option.id),
    )
}

/// Model lists for tests: the owner's own (a ChatGPT subscription, OpenAI and OpenRouter keys, the
/// bundled FluxRouter models).
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    pub(crate) fn entry(
        id: &str,
        name: &str,
        meta: serde_json::Value,
    ) -> (acp::ModelId, acp::ModelInfo) {
        let id = acp::ModelId::new(std::sync::Arc::from(id));
        (
            id.clone(),
            acp::ModelInfo::new(id, name.to_string()).meta(meta.as_object().cloned()),
        )
    }

    pub(crate) fn route(
        key: &str,
        word: &str,
        label: &str,
        badge: &str,
        ready: bool,
    ) -> serde_json::Value {
        serde_json::json!({
            "key": key, "label": label, "badge": badge,
            "reason": format!("reason for {word}"), "word": word, "ready": ready
        })
    }

    fn key_route(label: &str, badge: &str) -> serde_json::Value {
        serde_json::json!({ "label": label, "badge": badge, "kind": "Key" })
    }

    /// Signed in to a ChatGPT subscription with OPENAI_API_KEY and OPENROUTER_API_KEY set; FluxRouter
    /// signed in or not.
    pub(crate) fn owner_models(flux_signed_in: bool) -> ModelState {
        let openai = key_route("OpenAI key from OPENAI_API_KEY", "your OpenAI key");
        let openrouter = key_route(
            "OpenRouter key from OPENROUTER_API_KEY",
            "your OpenRouter key",
        );
        let flux_meta = if flux_signed_in {
            serde_json::json!({})
        } else {
            serde_json::json!({ "connect": "needs a Flux Router key (fluxrouter.ai)" })
        };
        let mut s = ModelState::default();
        for (id, info) in [
            entry(
                "chatgpt/gpt-6.2-astra",
                "gpt-6.2-astra (ChatGPT subscription)",
                serde_json::json!({
                    "supportsReasoningEffort": true,
                    "route": { "label": "ChatGPT subscription", "badge": "included in your ChatGPT subscription", "kind": "Subscription" },
                    "routes": [
                        route("chatgpt/gpt-6.2-astra", "chatgpt", "ChatGPT subscription", "included in your ChatGPT subscription", true),
                        route("openai-key/gpt-6.2-astra", "openai", "OpenAI key from OPENAI_API_KEY", "your OpenAI key", true),
                        route("openrouter/openai/gpt-6.2-astra", "openrouter", "OpenRouter key from OPENROUTER_API_KEY", "your OpenRouter key", true),
                    ],
                }),
            ),
            entry(
                "openai-key/gpt-6.2-astra",
                "gpt-6.2-astra (OpenAI key)",
                serde_json::json!({ "route": openai, "altRouteOf": "chatgpt/gpt-6.2-astra" }),
            ),
            entry(
                "openrouter/openai/gpt-6.2-astra",
                "openai/gpt-6.2-astra (OpenRouter key)",
                serde_json::json!({ "route": openrouter, "altRouteOf": "chatgpt/gpt-6.2-astra" }),
            ),
            entry(
                "openai-key/gpt-6.2-astra-healthcare",
                "gpt-6.2-astra-healthcare (OpenAI key)",
                serde_json::json!({ "route": openai }),
            ),
            entry(
                "openrouter/openai/gpt-6.2-astra-pro",
                "openai/gpt-6.2-astra-pro (OpenRouter key)",
                serde_json::json!({ "route": openrouter }),
            ),
            entry(
                "openai-key/gpt-5",
                "gpt-5 (OpenAI key)",
                serde_json::json!({ "route": openai }),
            ),
            // The bundled catalogue's FluxRouter entries (`default_models.json`).
            entry("gpt-5", "GPT-5", flux_meta.clone()),
            entry("claude-opus", "Claude Opus 5", flux_meta),
        ] {
            s.available.insert(id, info);
        }
        if flux_signed_in {
            // FluxRouter's own list, as signed in: pinned ids, dots as dashes.
            for (id, name) in [
                ("flux-pinned-gpt-6-2-astra", "GPT-6.2 Astra"),
                ("flux-pinned-gpt-6-3-astra", "GPT-6.3 Astra"),
                ("flux-pinned-gpt-6-1-sol", "GPT-6.1 Sol"),
            ] {
                let (id, info) = entry(id, name, serde_json::json!({}));
                s.available.insert(id, info);
            }
        }
        s.current = Some(acp::ModelId::new("chatgpt/gpt-6.2-astra"));
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_shell::sampling::types::ReasoningEffort;
    use std::sync::Arc;
    use unicode_width::UnicodeWidthStr;

    // ---- one list that chooses for you ----

    use super::fixtures::{entry, owner_models, route};

    fn three_way() -> ModelState {
        let routes = [
            route("grok-4.7", "flux", "Flux Router", "via Flux Router", true),
            route(
                "xai/grok-4.7",
                "grok",
                "Grok subscription",
                "included in your Grok subscription",
                true,
            ),
            route(
                "k/grok-4.7",
                "xai",
                "xAI key from XAI_API_KEY",
                "your xAI key",
                true,
            ),
        ];
        state(
            vec![
                entry(
                    "grok-4.7",
                    "Grok 4.7",
                    serde_json::json!({ "routes": routes }),
                ),
                entry(
                    "xai/grok-4.7",
                    "grok-4.7 (Grok subscription)",
                    serde_json::json!({ "altRouteOf": "grok-4.7" }),
                ),
                entry(
                    "k/grok-4.7",
                    "grok-4.7 (xAI key)",
                    serde_json::json!({ "altRouteOf": "grok-4.7" }),
                ),
                entry(
                    "flux-only",
                    "Flux Only",
                    serde_json::json!({ "connect": "needs a Flux Router key (fluxrouter.ai)" }),
                ),
            ],
            "grok-4.7",
        )
    }

    fn state(entries: Vec<(acp::ModelId, acp::ModelInfo)>, current: &str) -> ModelState {
        let mut s = ModelState::default();
        for (id, info) in entries {
            s.available.insert(id, info);
        }
        s.current = Some(acp::ModelId::new(std::sync::Arc::from(current)));
        s
    }

    fn rows(items: &[ArgItem]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|i| (i.display.clone(), i.description.clone()))
            .collect()
    }

    /// The owner's list (ChatGPT subscription, OpenAI and OpenRouter keys, not signed in to FluxRouter):
    /// a model reachable three ways is ONE row named by the model alone, every route on the row, the one
    /// Enter uses marked; one-route models name their route; the bundled FluxRouter GPT-5 is a dim route
    /// on the gpt-5 row, not a row of its own.
    #[test]
    fn each_model_is_one_row_named_by_the_model_with_its_routes_on_the_row() {
        let c = crate::glyphs::check_mark();
        let items = build_model_items(&owner_models(false));
        assert_eq!(
            rows(&items),
            vec![
                (
                    "gpt-6.2-astra (current)".to_owned(),
                    format!("Subscription {c} \u{b7} OpenAI \u{b7} OpenRouter  \u{2192} more")
                ),
                (
                    "gpt-6.2-astra-healthcare".to_owned(),
                    "OpenAI key".to_owned()
                ),
                (
                    "openai/gpt-6.2-astra-pro".to_owned(),
                    "OpenRouter key".to_owned()
                ),
                (
                    "gpt-5".to_owned(),
                    format!("OpenAI {c} \u{b7} FluxRouter (not signed in)  \u{2192} more")
                ),
                (
                    "Claude Opus 5".to_owned(),
                    "connect: needs a Flux Router key (fluxrouter.ai)".to_owned()
                ),
            ]
        );
        // Enter keeps the default route and the effort step: the bare name, a trailing space.
        assert_eq!(items[0].insert_text, "gpt-6.2-astra ");
        // A bare name another entry owns exactly ("GPT-5" is FluxRouter's) keeps the full name.
        assert_eq!(items[3].insert_text, "gpt-5 (OpenAI key)");
        for item in [&items[0], &items[3]] {
            assert!(item.description.width() <= ROUTE_LINE_BUDGET, "{item:?}");
        }
    }

    /// Signed in to FluxRouter, the same route is a normal one.
    #[test]
    fn signed_in_flux_is_a_normal_route() {
        let c = crate::glyphs::check_mark();
        let models = owner_models(true);
        let items = build_model_items(&models);
        let gpt5 = items.iter().find(|i| i.display == "gpt-5").unwrap();
        assert_eq!(
            gpt5.description,
            format!("OpenAI key {c} \u{b7} FluxRouter  \u{2192} more")
        );
        match run_with(&models, "gpt-5 via flux") {
            CommandResult::Action(Action::SetDefaultModel(id)) => {
                assert_eq!(id.0.as_ref(), "gpt-5")
            }
            other => panic!("expected SetDefaultModel, got {other:?}"),
        }
    }

    /// Signed in, FluxRouter lists `flux-pinned-gpt-6-2-astra` where the keys say `gpt-6.2-astra` and
    /// `openai/gpt-6.2-astra`: one model, so FluxRouter joins that row, and choosing it selects the pinned
    /// id. A FluxRouter model nothing else reaches keeps its own row.
    #[test]
    fn flux_pinned_ids_join_the_row_of_the_same_model() {
        let c = crate::glyphs::check_mark();
        let models = owner_models(true);
        let items = build_model_items(&models);
        assert_eq!(
            items[0].description,
            format!("Sub. {c} \u{b7} OpenAI \u{b7} OpenRouter \u{b7} FluxRouter \u{2192}")
        );
        let names: Vec<&str> = items.iter().map(|i| i.display.as_str()).collect();
        assert!(!names.contains(&"GPT-6.2 Astra"), "{names:?}");
        assert!(
            names.contains(&"GPT-6.3 Astra") && names.contains(&"GPT-6.1 Sol"),
            "{names:?}"
        );
        let (_, routes) = route_items_for(&models, "gpt-6.2-astra").unwrap();
        assert_eq!(routes[3].display, "FluxRouter");
        assert_eq!(routes[3].insert_text, "gpt-6.2-astra via flux");
        match run_with(&models, "gpt-6.2-astra via flux") {
            CommandResult::Action(Action::SetDefaultModel(id)) => {
                assert_eq!(id.0.as_ref(), "flux-pinned-gpt-6-2-astra")
            }
            other => panic!("expected SetDefaultModel, got {other:?}"),
        }
        // Its own name still selects it directly, as before.
        match run_with(&models, "GPT-6.2 Astra") {
            CommandResult::Action(Action::SetDefaultModel(id)) => {
                assert_eq!(id.0.as_ref(), "flux-pinned-gpt-6-2-astra")
            }
            other => panic!("expected SetDefaultModel, got {other:?}"),
        }
    }

    /// The ✓ marks the route in use: after `via openai` it sits on the OpenAI key, not the default.
    #[test]
    fn the_mark_follows_the_route_in_use() {
        let c = crate::glyphs::check_mark();
        let mut models = owner_models(false);
        models.current = Some(acp::ModelId::new("openai-key/gpt-6.2-astra"));
        let items = build_model_items(&models);
        assert_eq!(items[0].display, "gpt-6.2-astra (current)");
        assert_eq!(
            items[0].description,
            format!("Subscription \u{b7} OpenAI {c} \u{b7} OpenRouter  \u{2192} more")
        );
    }

    /// `/model` takes the bare name; everything else keeps the exact match it had.
    #[test]
    fn only_the_picker_accepts_the_bare_name() {
        let models = owner_models(false);
        assert_eq!(models.resolve_by_name_or_id("gpt-6.2-astra"), None);
        assert_eq!(
            models.resolve_picker_name("gpt-6.2-astra"),
            Some(acp::ModelId::new("chatgpt/gpt-6.2-astra"))
        );
    }

    /// Right/Tab on a row: the input names the model alone (`gpt-6.2-astra via `), and each row says what
    /// using that route means; no row names another route.
    #[test]
    fn the_route_step_names_the_model_alone_and_each_route_plainly() {
        let models = owner_models(false);
        let (query, items) = route_items_for(&models, "gpt-6.2-astra").expect("routes");
        assert_eq!(query, "gpt-6.2-astra via ");
        let shown: Vec<&str> = items.iter().map(|i| i.display.as_str()).collect();
        assert_eq!(
            shown,
            [
                "ChatGPT subscription (no per-token charge)",
                "OpenAI key (billed, from OPENAI_API_KEY)",
                "OpenRouter key (billed, from OPENROUTER_API_KEY)",
            ]
        );
        assert_eq!(items[1].insert_text, "gpt-6.2-astra via openai");
        // The full entry name still opens the same step.
        let (query, _) = route_items_for(&models, "gpt-6.2-astra (ChatGPT subscription)").unwrap();
        assert_eq!(query, "gpt-6.2-astra via ");
        // The gpt-5 row's step offers FluxRouter, dimmed, with the sign-in instruction.
        let (query, items) = route_items_for(&models, "gpt-5 (OpenAI key)").expect("routes");
        assert_eq!(query, "gpt-5 via ");
        let shown: Vec<&str> = items.iter().map(|i| i.display.as_str()).collect();
        assert_eq!(
            shown,
            [
                "OpenAI key (billed, from OPENAI_API_KEY)",
                "FluxRouter \u{2014} sign in with fuigo login (API key)"
            ]
        );
        assert!(!is_unavailable_route(&items[0]));
        assert!(is_unavailable_route(&items[1]));
    }

    /// The bare name and `via <route>` switch exactly as the full names did; FluxRouter while signed out
    /// shows the instruction and switches nothing.
    #[test]
    fn bare_names_and_routes_switch_to_the_same_entries() {
        let models = owner_models(false);
        for (args, want) in [
            ("gpt-6.2-astra", "chatgpt/gpt-6.2-astra"),
            (
                "gpt-6.2-astra (ChatGPT subscription)",
                "chatgpt/gpt-6.2-astra",
            ),
            ("gpt-6.2-astra via openai", "openai-key/gpt-6.2-astra"),
            (
                "gpt-6.2-astra via openrouter",
                "openrouter/openai/gpt-6.2-astra",
            ),
            ("gpt-6.2-astra via chatgpt", "chatgpt/gpt-6.2-astra"),
            ("gpt-5 (OpenAI key)", "openai-key/gpt-5"),
            ("gpt-5 via openai", "openai-key/gpt-5"),
            // An exact name still wins: `GPT-5` is FluxRouter's entry, as before.
            ("gpt-5", "gpt-5"),
        ] {
            match run_with(&models, args) {
                CommandResult::Action(Action::SetDefaultModel(id)) => {
                    assert_eq!(id.0.as_ref(), want, "{args}")
                }
                other => panic!("{args}: expected SetDefaultModel, got {other:?}"),
            }
        }
        match run_with(&models, "gpt-6.2-astra high") {
            CommandResult::Action(Action::SwitchModel { model_id, effort }) => {
                assert_eq!(model_id.0.as_ref(), "chatgpt/gpt-6.2-astra");
                assert_eq!(effort, Some(ReasoningEffort::High));
            }
            other => panic!("expected SwitchModel, got {other:?}"),
        }
        match run_with(&models, "gpt-5 via flux") {
            CommandResult::Message(m) => {
                assert!(m.starts_with(FLUX_SIGNED_OUT), "{m}")
            }
            other => panic!("expected the sign-in instruction, got {other:?}"),
        }
        // The effort step after the bare name.
        let effort = build_effort_items(&models, &acp::ModelId::new("chatgpt/gpt-6.2-astra"));
        assert!(
            effort
                .iter()
                .all(|i| i.insert_text.starts_with("gpt-6.2-astra "))
        );
        assert!(detect_effort_phase(&models, "gpt-6.2-astra ").is_some());
    }

    /// Typing a route word finds the models that route reaches.
    #[test]
    fn route_words_match_the_rows_with_that_route() {
        let items = build_model_items(&owner_models(false));
        let hits = |word: &str| -> Vec<String> {
            items
                .iter()
                .filter(|i| i.match_text.to_lowercase().contains(word))
                .map(|i| i.display.clone())
                .collect()
        };
        assert_eq!(
            hits("openrouter"),
            ["gpt-6.2-astra (current)", "openai/gpt-6.2-astra-pro"]
        );
        assert_eq!(hits("subscription"), ["gpt-6.2-astra (current)"]);
        assert_eq!(hits("flux"), ["gpt-5", "Claude Opus 5"]);
        assert_eq!(
            hits("key"),
            [
                "gpt-6.2-astra (current)",
                "gpt-6.2-astra-healthcare",
                "openai/gpt-6.2-astra-pro",
                "gpt-5"
            ]
        );
    }

    #[test]
    fn a_model_reachable_three_ways_is_one_row_naming_the_route_fuigo_will_use() {
        let c = crate::glyphs::check_mark();
        let items = build_model_items(&three_way());
        let grok: Vec<&ArgItem> = items
            .iter()
            .filter(|i| i.match_text.contains("rok"))
            .collect();
        assert_eq!(grok.len(), 1, "one row, not three: {:?}", rows(&items));
        assert_eq!(grok[0].display, "Grok 4.7 (current)");
        assert_eq!(
            grok[0].description,
            format!("FluxRouter {c} \u{b7} Subscription \u{b7} xAI key  \u{2192} more")
        );
    }

    /// Every row names its route: a single-route key model carries its own, and a row the agent sent
    /// no route for is on FluxRouter.
    #[test]
    fn single_route_rows_name_their_route() {
        let key_row = entry(
            "openai-key/gpt-5",
            "gpt-5 (OpenAI key)",
            serde_json::json!({ "route": { "label": "OpenAI key from OPENAI_API_KEY", "badge": "your OpenAI key", "kind": "Key" } }),
        );
        let plain = entry("flux-model", "Flux Model", serde_json::json!({}));
        let items = build_model_items(&state(vec![plain.clone(), key_row], "flux-model"));
        assert_eq!(
            rows(&items),
            [
                ("Flux Model (current)".to_owned(), "FluxRouter".to_owned()),
                ("gpt-5".to_owned(), "OpenAI key".to_owned()),
            ]
        );
    }

    /// 125 Flux models from `FUIGO_API_KEY`: every row says FluxRouter.
    #[test]
    fn a_list_of_only_flux_models_names_the_route_on_every_row() {
        let rows: Vec<_> = (0..125)
            .map(|n| {
                entry(
                    &format!("model-{n}"),
                    &format!("Model {n}"),
                    serde_json::json!({}),
                )
            })
            .collect();
        let items = build_model_items(&state(rows, "model-0"));
        assert_eq!(items.len(), 125);
        for item in &items {
            assert!(item.description.starts_with("FluxRouter"), "{item:?}");
        }
    }

    /// The welcome "Pick a model:" list and `/model` list the same models in the same order.
    #[test]
    fn the_welcome_list_matches_the_model_list() {
        let plain_rows = (0..3)
            .map(|n| {
                entry(
                    &format!("plain-{n}"),
                    &format!("Plain {n}"),
                    serde_json::json!({}),
                )
            })
            .collect();
        for models in [state(plain_rows, "plain-0"), three_way()] {
            let welcome: Vec<String> = models.usable_models().into_iter().map(|m| m.name).collect();
            let listed: Vec<String> = build_model_items(&models)
                .into_iter()
                .filter(|i| !i.description.starts_with("connect:"))
                .map(|i| i.display.trim_end_matches(" (current)").to_owned())
                .collect();
            assert!(!welcome.is_empty());
            assert_eq!(welcome, listed, "welcome and /model disagree");
        }
    }

    #[test]
    fn a_model_no_route_reaches_says_what_to_connect() {
        let items = build_model_items(&three_way());
        let flux_only = items.iter().find(|i| i.display == "Flux Only").unwrap();
        assert_eq!(
            flux_only.description,
            "connect: needs a Flux Router key (fluxrouter.ai)"
        );
    }

    #[test]
    fn via_lists_the_routes_each_saying_what_it_means() {
        let items = build_route_items(&three_way(), "Grok 4.7 via ").expect("route phase");
        // The dropdown ranks rows against the whole typed text (`Grok 4.7 via `), so match_text is the
        // full `<model> via <route>`; the bare route word matched nothing there.
        let words: Vec<&str> = items.iter().map(|i| i.match_text.as_str()).collect();
        assert_eq!(
            words,
            ["Grok 4.7 via flux", "Grok 4.7 via grok", "Grok 4.7 via xai"]
        );
        assert_eq!(items[1].insert_text, "Grok 4.7 via grok");
        assert_eq!(
            rows(&items),
            [
                ("FluxRouter".to_owned(), String::new()),
                (
                    "Grok subscription (no per-token charge)".to_owned(),
                    String::new()
                ),
                (
                    "xAI key (billed, from XAI_API_KEY)".to_owned(),
                    String::new()
                ),
            ]
        );
        // Not in the route phase, or a model with one route: nothing to offer.
        assert!(build_route_items(&three_way(), "Grok 4.7").is_none());
        assert!(build_route_items(&three_way(), "Flux Only via ").is_none());
    }

    #[test]
    fn choosing_a_route_switches_to_that_routes_entry() {
        let models = three_way();
        let result = run_with(&models, "Grok 4.7 via grok");
        match result {
            CommandResult::Action(Action::SetDefaultModel(id)) => {
                assert_eq!(id.0.as_ref(), "xai/grok-4.7")
            }
            other => panic!("expected SetDefaultModel, got {other:?}"),
        }
        match run_with(&models, "Grok 4.7 via nope") {
            CommandResult::Error(e) => {
                assert!(
                    e.contains("no `nope` route") && e.contains("flux, grok, xai"),
                    "{e}"
                )
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }

    fn run_with(models: &ModelState, args: &str) -> CommandResult {
        let bundle = crate::app::bundle::BundleState::default();
        let mut ctx = CommandExecCtx {
            models,
            session_id: None,
            bundle_state: &bundle,
            screen_mode: crate::app::ScreenMode::Inline,
            billing_surface_visible: true,
            usage_command_visible: true,
            pager_state: crate::settings::PagerLocalSnapshot::default(),
        };
        ModelCommand.run(&mut ctx, args)
    }

    fn model_with_reasoning(id: &str, name: &str) -> (acp::ModelId, acp::ModelInfo) {
        let id = acp::ModelId::new(Arc::from(id));
        let mut meta = serde_json::Map::new();
        meta.insert(
            "supportsReasoningEffort".into(),
            serde_json::Value::Bool(true),
        );
        let info = acp::ModelInfo::new(id.clone(), name.to_string())
            .meta(serde_json::Value::Object(meta).as_object().cloned());
        (id, info)
    }

    fn plain_model(id: &str, name: &str) -> (acp::ModelId, acp::ModelInfo) {
        let id = acp::ModelId::new(Arc::from(id));
        let info = acp::ModelInfo::new(id.clone(), name.to_string());
        (id, info)
    }

    static EMPTY_BUNDLE: crate::app::bundle::BundleState = crate::app::bundle::BundleState {
        has_cache: false,
        version: String::new(),
        personas: Vec::new(),
        roles: Vec::new(),
        agents: Vec::new(),
        skills: Vec::new(),
        persona_details: Vec::new(),
        role_details: Vec::new(),
    };

    fn dummy_exec_ctx(models: &ModelState) -> CommandExecCtx<'_> {
        CommandExecCtx {
            models,
            session_id: None,
            bundle_state: &EMPTY_BUNDLE,
            screen_mode: crate::app::ScreenMode::Inline,
            billing_surface_visible: true,
            usage_command_visible: true,
            pager_state: crate::settings::PagerLocalSnapshot {
                multiline_mode: false,
                yolo_mode: false,
                ..crate::settings::PagerLocalSnapshot::default()
            },
        }
    }

    #[test]
    fn split_trailing_token_splits_on_final_whitespace() {
        assert_eq!(
            split_trailing_token("Reasoning X high"),
            Some(("Reasoning X", "high"))
        );
        assert_eq!(
            split_trailing_token("reasoning-x  xhigh"),
            Some(("reasoning-x", "xhigh"))
        );
        // No interior whitespace, so nothing to split off
        assert!(split_trailing_token("reasoning-x-pro").is_none());
    }

    #[test]
    fn empty_query_returns_one_row_per_logical_model() {
        let mut state = ModelState::default();
        let (rid, rinfo) = model_with_reasoning("reasoning-x", "Reasoning X");
        let (pid, pinfo) = plain_model("grok-4.5", "Grok 4.5");
        state.available.insert(rid, rinfo);
        state.available.insert(pid, pinfo);

        let cmd = ModelCommand;
        let ctx = AppCtx {
            models: &state,
            cwd: std::path::Path::new("."),
            has_session_announcements: false,
            billing_surface_visible: true,
            usage_command_visible: true,
            workflows_available: true,
            saved_workflows: &[],
            workflow_runs: &[],
            screen_mode: crate::app::ScreenMode::Fullscreen,
            current_title: None,
        };
        let items = cmd.suggest_args(&ctx, "").unwrap();
        assert_eq!(items.len(), 2, "model phase: one row per logical model");

        // A reasoning model has a trailing space in insert_text
        // The prompt widget reads it to keep the dropdown open after Enter so the effort sub-menu can render
        let reasoning = items.iter().find(|i| i.display == "Reasoning X").unwrap();
        assert_eq!(reasoning.insert_text, "Reasoning X ");

        // A plain model has no trailing space, so Enter commits immediately
        let plain = items.iter().find(|i| i.display == "Grok 4.5").unwrap();
        assert_eq!(plain.insert_text, "Grok 4.5");
    }

    #[test]
    fn trailing_space_after_reasoning_model_enters_effort_phase() {
        let mut state = ModelState::default();
        let (id, info) = model_with_reasoning("reasoning-x", "Reasoning X");
        state.available.insert(id, info);

        let cmd = ModelCommand;
        let ctx = AppCtx {
            models: &state,
            cwd: std::path::Path::new("."),
            has_session_announcements: false,
            billing_surface_visible: true,
            usage_command_visible: true,
            workflows_available: true,
            saved_workflows: &[],
            workflow_runs: &[],
            screen_mode: crate::app::ScreenMode::Fullscreen,
            current_title: None,
        };
        // The args query has a trailing space, so this is the effort phase
        // Items come out ordered xhigh to low (strongest first) per EFFORT_LEVELS
        let items = cmd.suggest_args(&ctx, "Reasoning X ").unwrap();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].insert_text, "Reasoning X xhigh");
        assert_eq!(items[1].insert_text, "Reasoning X high");
        assert_eq!(items[2].insert_text, "Reasoning X medium");
        assert_eq!(items[3].insert_text, "Reasoning X low");
        // Display is just the level so the user sees a clean column.
        assert_eq!(items[0].display, "xhigh");
        // match_text carries the sort-key prefix that forces the matcher's alphabetical tiebreak to render rows in EFFORT_LEVELS order
        assert!(items[0].match_text.starts_with("a "));
        assert!(items[3].match_text.starts_with("d "));
    }

    #[test]
    fn partial_effort_query_still_in_effort_phase() {
        let mut state = ModelState::default();
        let (id, info) = model_with_reasoning("reasoning-x", "Reasoning X");
        state.available.insert(id, info);

        let cmd = ModelCommand;
        let ctx = AppCtx {
            models: &state,
            cwd: std::path::Path::new("."),
            has_session_announcements: false,
            billing_surface_visible: true,
            usage_command_visible: true,
            workflows_available: true,
            saved_workflows: &[],
            workflow_runs: &[],
            screen_mode: crate::app::ScreenMode::Fullscreen,
            current_title: None,
        };
        // Still in effort phase; the matcher upstream narrows to high and xhigh
        let items = cmd.suggest_args(&ctx, "Reasoning X h").unwrap();
        assert_eq!(items.len(), 4);
    }

    #[test]
    fn partial_model_query_stays_in_model_phase() {
        let mut state = ModelState::default();
        let (id, info) = model_with_reasoning("reasoning-x", "Reasoning X");
        state.available.insert(id, info);

        let cmd = ModelCommand;
        let ctx = AppCtx {
            models: &state,
            cwd: std::path::Path::new("."),
            has_session_announcements: false,
            billing_surface_visible: true,
            usage_command_visible: true,
            workflows_available: true,
            saved_workflows: &[],
            workflow_runs: &[],
            screen_mode: crate::app::ScreenMode::Fullscreen,
            current_title: None,
        };
        // No trailing space: the user is still typing the model name
        let items = cmd.suggest_args(&ctx, "Reason").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].insert_text, "Reasoning X ");
    }

    #[test]
    fn run_parses_model_plus_effort_when_supported() {
        let mut state = ModelState::default();
        let (id, info) = model_with_reasoning("reasoning-x", "Reasoning X");
        state.available.insert(id, info);
        let mut ctx = dummy_exec_ctx(&state);
        let result = ModelCommand.run(&mut ctx, "Reasoning X xhigh");
        match result {
            CommandResult::Action(Action::SwitchModel { model_id, effort }) => {
                assert_eq!(model_id.0.as_ref(), "reasoning-x");
                assert_eq!(effort, Some(ReasoningEffort::Xhigh));
            }
            other => panic!("expected SwitchModel with effort, got {other:?}"),
        }
    }

    #[test]
    fn run_rejects_unoffered_effort_with_effort_error_not_unknown_model() {
        // Regression: previously `resolve_effort_token_for` returned None and the handler fell through to `Unknown model: Reasoning X none`
        let mut state = ModelState::default();
        let (id, info) = model_with_reasoning("reasoning-x", "Reasoning X");
        state.available.insert(id, info);
        let mut ctx = dummy_exec_ctx(&state);
        let result = ModelCommand.run(&mut ctx, "Reasoning X none");
        match result {
            CommandResult::Error(msg) => {
                assert!(
                    msg.contains("unknown effort level 'none'"),
                    "expected effort error, got {msg}"
                );
                assert!(
                    msg.contains("use one of:"),
                    "expected offered levels in message, got {msg}"
                );
                assert!(
                    !msg.to_lowercase().contains("unknown model"),
                    "must not misreport as unknown model: {msg}"
                );
                let offered = msg.split_once("; ").map(|(_, r)| r).unwrap_or("");
                assert!(
                    !offered.contains("none"),
                    "must not list none as offered: {msg}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn run_prefers_full_multi_word_model_name_over_prefix_plus_effort() {
        // The catalog has both "Fuigo" (reasoning) and "Grok 4.5"
        // `/model Grok 4.5` must select the full name, not treat "4.5" as an effort on "Fuigo"
        let mut state = ModelState::default();
        let (short_id, short_info) = model_with_reasoning("fuigo", "Fuigo");
        let (long_id, long_info) = model_with_reasoning("grok-4.5", "Grok 4.5");
        state.available.insert(short_id, short_info);
        state.available.insert(long_id.clone(), long_info);
        let mut ctx = dummy_exec_ctx(&state);
        let result = ModelCommand.run(&mut ctx, "Grok 4.5");
        match result {
            CommandResult::Action(Action::SetDefaultModel(resolved_id)) => {
                assert_eq!(resolved_id, long_id);
            }
            other => panic!("expected SetDefaultModel(Grok 4.5), got {other:?}"),
        }
    }

    #[test]
    fn run_rejects_effort_for_non_reasoning_model() {
        let mut state = ModelState::default();
        let (id, info) = plain_model("grok-4.5", "Grok 4.5");
        state.available.insert(id, info);
        let mut ctx = dummy_exec_ctx(&state);
        let result = ModelCommand.run(&mut ctx, "Grok 4.5 high");
        // Falls through to "is the whole string a model name?", which it isn't, so we get an Unknown error
        assert!(matches!(result, CommandResult::Error(_)));
    }

    /// The bare `/model <name>` form dispatches `Action::SetDefaultModel(<ModelId>)` instead of the legacy `Action::SwitchModel { effort: None }`.
    /// The dispatcher routes it through both `Effect::SwitchModel` (session mutation) and `Effect::PersistSetting` (next-session default).
    ///
    /// The payload is the typed `acp::ModelId` (resolved at the slash boundary), not a String.
    #[test]
    fn run_bare_model_name_dispatches_set_default_model() {
        let mut state = ModelState::default();
        let (id, info) = plain_model("grok-4.5", "Grok 4.5");
        state.available.insert(id.clone(), info);
        let mut ctx = dummy_exec_ctx(&state);
        let result = ModelCommand.run(&mut ctx, "Grok 4.5");
        match result {
            CommandResult::Action(Action::SetDefaultModel(resolved_id)) => {
                assert_eq!(resolved_id, id);
            }
            other => panic!("expected Action::SetDefaultModel(<id>), got {other:?}"),
        }
    }

    /// Case-insensitive matching against the catalog: `/model grok 4.5` resolves
    /// to the same `ModelId` as `/model Grok 4.5`.
    ///
    /// The catalog entry is a protected wire value the rebrand left as
    /// "grok-4.5"/"Grok 4.5"; the transform rewrote the lookup ARGUMENT anyway,
    /// since there it is only a string, and the test started asking for a model
    /// that is not in the catalog.
    #[test]
    fn run_set_default_model_resolves_case_insensitively() {
        let mut state = ModelState::default();
        let (id, info) = plain_model("grok-4.5", "Grok 4.5");
        state.available.insert(id.clone(), info);
        let mut ctx = dummy_exec_ctx(&state);
        let result = ModelCommand.run(&mut ctx, "grok 4.5");
        match result {
            CommandResult::Action(Action::SetDefaultModel(resolved_id)) => {
                assert_eq!(resolved_id, id);
            }
            other => panic!("expected Action::SetDefaultModel(<id>), got {other:?}"),
        }
    }
}
