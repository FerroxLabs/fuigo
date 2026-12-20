//! The gateway's debug log never holds an MCP sign-in URL (R-180 (1)). Own file: the fuigo-shell send-site scan (WF-4)
//! skips `*_tests.rs`.

use std::sync::{Arc, Mutex};

use agent_client_protocol::{self as acp, Client as _};
use serde_json::{json, value::RawValue};

use super::acp_gateway;

/// Collects the message of every event.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<String>>);

impl tracing::field::Visit for &Log {
    fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.lock().unwrap().push_str(&format!("{value:?}\n"));
    }
}

impl tracing::Subscriber for Log {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut &*self);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn raw(value: serde_json::Value) -> Arc<RawValue> {
    serde_json::value::to_raw_value(&value).unwrap().into()
}

struct Pager(Arc<Mutex<Vec<String>>>);

#[async_trait::async_trait(?Send)]
impl acp::Client for Pager {
    async fn request_permission(
        &self,
        _: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        unimplemented!()
    }
    async fn session_notification(&self, _: acp::SessionNotification) -> acp::Result<()> {
        Ok(())
    }
    async fn ext_notification(&self, args: acp::ExtNotification) -> acp::Result<()> {
        self.0.lock().unwrap().push(args.params.get().to_owned());
        Ok(())
    }
    async fn ext_method(&self, args: acp::ExtRequest) -> acp::Result<acp::ExtResponse> {
        Ok(acp::ExtResponse::new(args.params))
    }
}

/// Every place that logs a whole message (as sent, as forwarded, and the response), with `authUrl` at the top and nested.
#[tokio::test]
async fn the_debug_log_holds_no_sign_in_url() {
    const URL: &str = "https://as.example/authorize?state=FAKE-STATE";
    let log = Log::default();
    let _log = tracing::subscriber::set_default(log.clone());
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let pager = Pager(delivered.clone());
    tokio::task::LocalSet::new()
        .run_until(async {
            let (sender, receiver) = acp_gateway::<acp::AgentSide, _>(pager);
            tokio::task::spawn_local(receiver.with_tracing(true).run());
            let sender = sender.with_tracing(true);
            let status = raw(json!({ "name": "as1", "status": "needsauth", "authUrl": URL }));
            sender
                .ext_notification(acp::ExtNotification::new("fuigo/mcp/server_status", status))
                .await
                .unwrap();
            let nested = raw(json!({ "servers": [{ "name": "as2", "authUrl": URL }] }));
            let reply = sender
                .ext_method(acp::ExtRequest::new("fuigo/mcp/list", nested))
                .await
                .unwrap();
            assert!(reply.0.get().contains(URL), "the reply itself is complete");
        })
        .await;
    assert!(
        delivered.lock().unwrap()[0].contains(URL),
        "the client still gets the URL"
    );

    let log = log.0.lock().unwrap();
    // A notification is queued, so only its delivery is logged.
    assert_eq!(log.matches("as1").count(), 1, "the delivery: {log}");
    assert_eq!(
        log.matches("as2").count(),
        3,
        "both hops and the response: {log}"
    );
    assert!(
        !log.contains("FAKE-STATE"),
        "the sign-in URL is logged: {log}"
    );
}
