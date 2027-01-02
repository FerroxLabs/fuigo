use agent_client_protocol::{self as acp};

use crate::agent::handlers::model_switch::{self, ConfigNotice};
use crate::agent::mvp_agent::MvpAgent;
use crate::agent::session_config::{CONFIG_ID_MODEL, CONFIG_ID_REASONING_EFFORT};

pub(crate) async fn apply(
    agent: &MvpAgent,
    args: acp::SetSessionConfigOptionRequest,
) -> Result<acp::SetSessionConfigOptionResponse, acp::Error> {
    let connection = crate::agent::mvp_agent::leader_connection_id(args.meta.as_ref());
    let acp::SetSessionConfigOptionRequest {
        session_id,
        config_id,
        value,
        ..
    } = args;

    let usage = match config_id.0.as_ref() {
        CONFIG_ID_MODEL => {
            let value_id = value
                .as_value_id()
                .ok_or_else(|| crate::acp_error::invalid_params("model requires a string value"))?;
            let request = acp::SetSessionModelRequest::new(
                session_id.clone(),
                acp::ModelId::new(value_id.0.clone()),
            );
            agent
                .set_model_gated(request, connection)
                .await?
                .meta
                .and_then(|mut meta| meta.remove("usage"))
        }
        CONFIG_ID_REASONING_EFFORT => {
            let value_id = value.as_value_id().ok_or_else(|| {
                crate::acp_error::invalid_params("reasoning_effort requires a string value")
            })?;
            // The selector is resolved inside `apply_reasoning_effort` under the config lock, so
            // it is validated against the model the effort will actually run on.
            model_switch::apply_reasoning_effort(
                agent,
                session_id.clone(),
                value_id.0.as_ref(),
                ConfigNotice::Send,
            )
            .await?;
            None
        }
        other => {
            return Err(crate::acp_error::invalid_params(format!(
                "unknown config option: {other}"
            )));
        }
    };

    let options = agent.acp_config_options_for_session(&session_id).await;
    let mut response = acp::SetSessionConfigOptionResponse::new(options);
    if let Some(usage) = usage {
        response
            .meta
            .get_or_insert_with(Default::default)
            .insert("usage".into(), usage);
    }
    Ok(response)
}
