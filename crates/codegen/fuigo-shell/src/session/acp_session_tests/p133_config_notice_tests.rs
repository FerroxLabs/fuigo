//! P133: the config notice (a refused reference to the saved API key) goes out as a session notification, and, like the
//! other intake diagnostics, leaves the first-output window open. Red first.

use super::support::*;
use super::*;

#[test]
fn a_certificate_store_timeout_reaches_the_host_once() {
    use crate::extensions::notification::notify_native_store_timeout;
    use fuigo_acp_lib::{AcpAgentGatewaySender, AcpClientMessage};

    let sent = std::sync::Mutex::new(false);
    let (closed_tx, closed_rx) = tokio::sync::mpsc::unbounded_channel();
    drop(closed_rx);
    notify_native_store_timeout(
        &AcpAgentGatewaySender::new(closed_tx),
        "closed".into(),
        &sent,
    );

    let (tx, mut host) = tokio::sync::mpsc::unbounded_channel();
    let (other_tx, mut other_host) = tokio::sync::mpsc::unbounded_channel();
    let gateway = AcpAgentGatewaySender::new(tx);
    let other_gateway = AcpAgentGatewaySender::new(other_tx);
    notify_native_store_timeout(&gateway, "first".into(), &sent);
    notify_native_store_timeout(&other_gateway, "second".into(), &sent);

    let AcpClientMessage::ExtNotification(notification) = host.try_recv().unwrap() else {
        panic!("host expected a session notification");
    };
    assert_eq!(
        notification.request.method.as_ref(),
        "fuigo/session_notification"
    );
    let notice: serde_json::Value =
        serde_json::from_str(notification.request.params.get()).unwrap();
    assert_eq!(notice["sessionId"], "first");
    assert_eq!(notice["update"]["sessionUpdate"], "config_notice");
    assert_eq!(
        notice["update"]["message"],
        "Fuigo couldn't read this computer's certificates in time and started without them. If you need a company certificate, restart Fuigo."
    );
    assert!(host.try_recv().is_err());
    assert!(other_host.try_recv().is_err());
}

#[tokio::test]
async fn a_config_notice_reaches_the_client_as_a_session_notification() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx) = build_actor().await;
            actor.send_fuigo_notification_transient(FuigoSessionUpdate::ConfigNotice {
                message: "/w/repo/.fuigo/config.toml: `mcp_servers.s.env.T` names FUIGO_API_KEY"
                    .into(),
            });
            let mut seen = Vec::new();
            while let Ok(msg) = gateway_rx.try_recv() {
                if let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg
                    && args.request.method.as_ref() == "fuigo/session_notification"
                {
                    let params: serde_json::Value =
                        serde_json::from_str(args.request.params.get()).unwrap();
                    if params["update"]["sessionUpdate"] == "config_notice" {
                        seen.push(
                            params["update"]["message"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                        );
                    }
                }
            }
            assert_eq!(seen.len(), 1, "{seen:?}");
            assert!(seen[0].contains("FUIGO_API_KEY"));
        })
        .await;
}
