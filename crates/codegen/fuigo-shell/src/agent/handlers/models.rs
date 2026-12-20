//! `fuigo/models/list`: the model catalog for one-shot consumers.

use agent_client_protocol::{self as acp};

use super::super::mvp_agent::MvpAgent;
use crate::session::ExtMethodResult;

/// Returns the model state after a bounded wait for the first catalog.
/// Process chat mode serves the chat catalog, as `initialize` does.
/// An optional `{"refresh": "force" | "revalidate"}` refreshes the catalog first (W-CLI-06, W-CLI-26); without it
/// the list is served exactly as before. `"force"` with a `"provider"` refreshes that `[model_providers.<id>]` entry only.
pub(crate) async fn handle(
    agent: &MvpAgent,
    args: &acp::ExtRequest,
) -> Result<acp::ExtResponse, acp::Error> {
    use crate::agent::models::CatalogRefresh;
    let refresh = CatalogRefresh::from_params(&args.params);
    let provider = named_provider(&args.params);
    let mut refresh_failed = refresh == Some(CatalogRefresh::Force) && provider.is_none();
    let state = if crate::agent::chat_modes::process_chat_mode_enabled() {
        agent.chat_modes.model_state().await
    } else {
        match (refresh, provider) {
            (Some(CatalogRefresh::Force), Some(id)) => refresh_provider(agent, &id).await,
            (Some(refresh), _) => {
                refresh_failed = !agent.models_manager.refresh_catalog(refresh).await
            }
            (None, _) => {}
        }
        agent.models_manager.wait_for_first_catalog().await;
        agent.model_state(None)
    };
    if refresh_failed {
        ExtMethodResult::partial(state, "Could not refresh models")
    } else {
        ExtMethodResult::success(state)
    }
    .to_ext_response()
    .map_err(|e| crate::acp_error::internal_error(e.to_string()))
}

fn named_provider(params: &serde_json::value::RawValue) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Params {
        provider: Option<String>,
    }
    serde_json::from_str::<Params>(params.get()).ok()?.provider
}

/// List one provider entry's models now (R-221 (3)): its credential helper runs if it must and no other provider's does,
/// and the Flux catalog is not refetched. The catalog is then resolved again, which also takes in a list the client
/// has just cached.
async fn refresh_provider(agent: &MvpAgent, id: &str) {
    let disabled = crate::auth::key_models::model_refresh_disabled(
        std::env::var_os("FUIGO_DISABLE_MODEL_REFRESH").as_deref(),
    );
    if let Some(home) = fuigo_dirs::resolve_fuigo_home()
        && !disabled
    {
        let (providers, auth_providers) = {
            let cfg = agent.cfg.borrow();
            (cfg.model_providers.clone(), cfg.auth_providers.clone())
        };
        crate::auth::key_models::refresh_config_providers(
            std::path::Path::new(&home),
            &providers,
            &auth_providers,
            |name| std::env::var(name).ok(),
            Some(id),
            true,
        )
        .await;
    }
    let cfg = agent.cfg.borrow().clone();
    agent.models_manager.apply_config(cfg);
}

#[cfg(test)]
#[path = "models_tests.rs"]
mod tests;
