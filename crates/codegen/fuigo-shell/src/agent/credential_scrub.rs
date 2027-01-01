//! P70b display sink on the ACP reply rail: every `acp::Error` the agent returns to a client has the credentials this
//! process sent upstream replaced (exact match, [`fuigo_telemetry::sent_credentials`]).
//!
//! An upstream that echoes a key back puts it in the error text the sampler hands the shell. The shell classifies that
//! text as it arrived (retry, compact, re-auth) and builds the `acp::Error` from it; this wrapper scrubs the error
//! only as it leaves the agent, after every decision has been made. It is the one place every reply passes through,
//! whatever method produced the error and whichever transport (stdio, the relay bridge, the in-process leader) carries
//! it. Successful results are not touched: some carry data a client acts on.

use std::cell::RefCell;
use std::collections::HashMap;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use agent_client_protocol::{self as acp};
use fuigo_acp_lib::LineBufferedRead;
use fuigo_telemetry::sent_credentials;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Scrub display text and provider-supplied hold details. Agent-written discriminators drive client decisions.
pub fn scrub_acp_error(mut err: acp::Error) -> acp::Error {
    if let Some(upstream) = err.data.as_mut().and_then(|data| data.get_mut("upstream")) {
        fuigo_sampling_types::upstream_vocab::project_json(upstream);
    }
    if sent_credentials::is_empty() {
        // Nothing was sent, so nothing in the text can have been replaced: the reply stays byte-for-byte what the
        // agent built (frozen wire goldens pin it) and a client reads the text, as before.
        return err;
    }
    // A client-supplied model id is not an upstream failure to classify.
    if !crate::acp_error::is_model_unavailable(&err) {
        stamp_error_verdicts(&mut err);
    }
    sent_credentials::scrub_in_place(&mut err.message);
    match err.data.as_mut() {
        Some(serde_json::Value::String(text)) => {
            sent_credentials::scrub_in_place(text);
        }
        Some(data) => {
            for path in ["/message", "/response_headers/x-flux-hold-reason"] {
                if let Some(serde_json::Value::String(text)) = data.pointer_mut(path) {
                    sent_credentials::scrub_in_place(text);
                }
            }
            if let Some(fields) = data.pointer_mut("/body/provider_specific_fields") {
                sent_credentials::scrub_json_strings(fields);
            }
        }
        None => {}
    }
    err
}

/// P119: put the typed verdicts a client decides on into `data.verdicts` of a model-request failure, computed from
/// the human text as it stands NOW, which is before [`scrub_acp_error`] replaces anything in it. After this the
/// pager (and any other client) never has to read the words of the text to decide: the text is for display only.
///
/// Every error with an object `data` and a string `message` is stamped (that is every typed error the shell builds,
/// see `crate::acp_error`; a persistence failure that is a disk-full needs its verdict as much as a model failure
/// does). An existing `verdicts` is kept.
fn stamp_error_verdicts(err: &mut acp::Error) {
    use crate::sampling::error_verdicts::{ERROR_VERDICTS_DATA_KEY, ErrorVerdicts};
    let Some(serde_json::Value::Object(map)) = err.data.as_mut() else {
        return;
    };
    if map.contains_key(ERROR_VERDICTS_DATA_KEY) {
        return;
    }
    let kind = map
        .get(crate::acp_error::ERROR_KIND_DATA_KEY)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let Some(text) = map.get("message").and_then(serde_json::Value::as_str) else {
        return;
    };
    let status = map
        .get("http_status")
        .and_then(serde_json::Value::as_u64)
        .and_then(|status| u16::try_from(status).ok());
    let verdicts = ErrorVerdicts::for_error(status, kind.as_deref(), text);
    if let Ok(value) = serde_json::to_value(verdicts) {
        map.insert(ERROR_VERDICTS_DATA_KEY.to_owned(), value);
    }
}

const MODEL_SWITCH_SUMMARY_TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) fn switch_summary_error(cancelled: bool, detail: &str) -> acp::Error {
    let code = if cancelled { -32800 } else { -32603 };
    let message = format!("Continuing on the previous model. {detail}");
    acp::Error::new(code, message.clone()).data(crate::acp_error::error_data_with_fields(
        crate::acp_error::AcpErrorKind::Internal,
        message,
        serde_json::json!({"code": "model_switch_summary"}),
    ))
}

#[derive(Debug, Default)]
pub(crate) struct SwitchBilling {
    pub(crate) liable: bool,
    pub(crate) settled: bool,
    pub(crate) ledger: Option<fuigo_chat_state::UsageLedger>,
    pub(crate) reply: Option<crate::extensions::notification::PromptUsage>,
}

#[derive(Debug)]
#[doc(hidden)]
pub struct SwitchControl {
    owner: Arc<CancellationToken>,
    pub(crate) cancel: CancellationToken,
    transport: CancellationToken,
    deadline: Instant,
    pub(crate) dispatched: AtomicBool,
    pub(crate) checkpoint: crate::session::persistence::AckGate,
    pub(crate) billing: std::sync::Mutex<SwitchBilling>,
}

impl SwitchControl {
    #[cfg(test)]
    pub(crate) fn for_test(session_id: &acp::SessionId) -> Arc<Self> {
        SwitchConnection {
            lifetime: Arc::new(CancellationToken::new()),
            transport: CancellationToken::new(),
            requests: RefCell::new(HashMap::new()),
        }
        .request(session_id)
    }

    pub(crate) fn same_owner(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.owner, &other.owner)
    }

    pub(crate) fn stop(&self) {
        self.checkpoint.abandon();
        self.cancel.cancel();
    }

    pub(crate) fn check(&self) -> acp::Result<()> {
        if self.cancel.is_cancelled() || self.transport.is_cancelled() {
            Err(switch_summary_error(
                true,
                "The model change was cancelled.",
            ))
        } else if Instant::now() >= self.deadline {
            Err(switch_summary_error(
                false,
                "The history summary timed out after five minutes.",
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) fn claim(&self) -> acp::Result<()> {
        self.check()?;
        if self.checkpoint.start() {
            Ok(())
        } else {
            Err(switch_summary_error(
                true,
                "The model change was cancelled.",
            ))
        }
    }

    pub(crate) async fn stopped(&self) -> acp::Error {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {}
            _ = self.transport.cancelled() => {}
            _ = tokio::time::sleep_until(self.deadline) => {}
        }
        self.check().expect_err("switch was stopped")
    }

    pub(crate) async fn wait<T>(&self, work: impl Future<Output = T>) -> acp::Result<T> {
        tokio::select! {
            biased;
            error = self.stopped() => Err(error),
            value = work => Ok(value),
        }
    }
}

struct SwitchConnection {
    lifetime: Arc<CancellationToken>,
    transport: CancellationToken,
    requests: RefCell<HashMap<acp::SessionId, Vec<Weak<SwitchControl>>>>,
}

impl SwitchConnection {
    fn request(&self, session_id: &acp::SessionId) -> Arc<SwitchControl> {
        let control = Arc::new(SwitchControl {
            owner: self.lifetime.clone(),
            cancel: self.lifetime.child_token(),
            transport: self.transport.clone(),
            deadline: Instant::now() + MODEL_SWITCH_SUMMARY_TIMEOUT,
            dispatched: Default::default(),
            checkpoint: Default::default(),
            billing: Default::default(),
        });
        let mut requests = self.requests.borrow_mut();
        requests.retain(|_, pending| {
            pending.retain(|request| request.strong_count() != 0);
            !pending.is_empty()
        });
        requests
            .entry(session_id.clone())
            .or_default()
            .push(Arc::downgrade(&control));
        control
    }
}

tokio::task_local! {
    pub(crate) static SWITCH_REQUEST: Arc<SwitchControl>;
    static SWITCH_STOP: Rc<SwitchConnection>;
}

pub(crate) fn stop_model_switch(session_id: &acp::SessionId, pick: Option<&SwitchControl>) -> bool {
    SWITCH_STOP
        .try_with(|owner| {
            if let Some(pick) = pick.filter(|pick| Arc::ptr_eq(&pick.owner, &owner.lifetime)) {
                pick.stop();
                true
            } else {
                let requests = owner.requests.borrow();
                let mut stopped = false;
                for request in requests
                    .get(session_id)
                    .into_iter()
                    .flatten()
                    .filter_map(Weak::upgrade)
                {
                    request.stop();
                    stopped = true;
                }
                stopped
            }
        })
        .unwrap_or(false)
}

/// An [`acp::Agent`] whose errors go through [`scrub_acp_error`]. Results pass through unchanged.
///
/// It also fits each error to its client: the over-cap facts
/// ([`OVER_CAP_DATA_CAPABILITY`](crate::sampling::error::OVER_CAP_DATA_CAPABILITY)) leave only for a client whose
/// `initialize` asked for them. Behind a leader ([`Self::behind_leader`]) they always pass: the leader fits them per
/// client.
///
/// The direct client's partial-cost preference is shared with the connection's [`FitPartialCost`].
pub struct ScrubSentCredentials<A>(
    A,
    std::cell::Cell<bool>,
    std::cell::Cell<bool>,
    bool,
    Arc<AtomicBool>,
    CancellationToken,
    RefCell<HashMap<Option<u64>, Rc<SwitchConnection>>>,
    Option<RelaySwitchLifetime>,
);

pub(crate) type RelaySwitchLifetime = Arc<parking_lot::Mutex<CancellationToken>>;

/// Writes a direct connection's lines, each usage object fitted to the client
/// ([`fit_partial_cost`](crate::extensions::notification::fit_partial_cost)). The ACP library hands over one whole line
/// per write.
struct FitPartialCost<W> {
    inner: W,
    wanted: Option<Arc<AtomicBool>>,
    transport: CancellationToken,
    /// What is left to write of a line that was changed.
    fitted: Option<Vec<u8>>,
}

impl<W: futures::AsyncWrite + Unpin> futures::AsyncWrite for FitPartialCost<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        line: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        if this.fitted.is_none()
            && let Some(wanted) = &this.wanted
        {
            this.fitted = std::str::from_utf8(line).ok().and_then(|line| {
                let wanted = wanted.load(Ordering::Relaxed);
                let fitted = crate::extensions::notification::fit_partial_cost(line, wanted)?;
                Some((fitted + "\n").into_bytes())
            });
        }
        let Some(fitted) = &mut this.fitted else {
            let result = Pin::new(&mut this.inner).poll_write(cx, line);
            if matches!(&result, Poll::Ready(Err(_)) | Poll::Ready(Ok(0))) {
                this.transport.cancel();
            }
            return result;
        };
        while !fitted.is_empty() {
            match std::task::ready!(Pin::new(&mut this.inner).poll_write(cx, fitted)) {
                Ok(n) if n != 0 => drop(fitted.drain(..n)),
                result => {
                    this.transport.cancel();
                    return Poll::Ready(
                        result.and_then(|_| Err(std::io::ErrorKind::WriteZero.into())),
                    );
                }
            }
        }
        this.fitted = None;
        Poll::Ready(Ok(line.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        if matches!(&result, Poll::Ready(Err(_))) {
            self.transport.cancel();
        }
        result
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.transport.cancel();
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

const LAUNCH_CONFLICT: &str = "launchCredentialConflict";

pub(crate) fn launch_key_conflict() -> acp::Error {
    crate::acp_error::invalid_params_with_code(LAUNCH_CONFLICT, crate::auth::launch_auth_refusal())
}

impl<A> ScrubSentCredentials<A> {
    pub fn new(agent: A) -> Self {
        Self(
            agent,
            std::cell::Cell::new(false),
            std::cell::Cell::new(false),
            false,
            Arc::default(),
            CancellationToken::new(),
            RefCell::default(),
            None,
        )
    }

    /// The agent behind a leader, which fits every error to its own client before sending it on.
    pub fn behind_leader(agent: A) -> Self {
        Self(
            agent,
            std::cell::Cell::new(false),
            std::cell::Cell::new(true),
            true,
            Arc::default(),
            CancellationToken::new(),
            RefCell::default(),
            None,
        )
    }

    pub(crate) fn with_transport(
        mut self,
        token: CancellationToken,
        relay: Option<RelaySwitchLifetime>,
    ) -> Self {
        self.5 = token;
        self.7 = relay;
        self
    }

    fn connection_id(&self, meta: Option<&acp::Meta>) -> Option<u64> {
        self.3
            .then(|| crate::agent::mvp_agent::leader_connection_id(meta))
            .flatten()
    }

    fn switch_connection(&self, meta: Option<&acp::Meta>) -> Option<Rc<SwitchConnection>> {
        self.6.borrow().get(&self.connection_id(meta)).cloned()
    }

    fn fit(&self, err: acp::Error) -> acp::Error {
        let mut err = scrub_acp_error(err);
        if !self.2.get() {
            crate::sampling::error::strip_over_cap_data(err.data.as_mut());
        }
        err
    }

    fn require_matching_launch_auth(&self) -> acp::Result<()> {
        if self.1.get() {
            return Err(launch_key_conflict());
        }
        Ok(())
    }
}

#[async_trait::async_trait(?Send)]
impl<A: acp::Agent> acp::Agent for ScrubSentCredentials<A> {
    async fn initialize(
        &self,
        args: acp::InitializeRequest,
    ) -> acp::Result<acp::InitializeResponse> {
        if !self.3 {
            self.2.set(crate::sampling::error::over_cap_data_wanted(
                args.client_capabilities.meta.as_ref(),
            ));
            self.4.store(
                crate::extensions::notification::partial_cost_wanted(
                    args.client_capabilities.meta.as_ref(),
                ),
                Ordering::Relaxed,
            );
        }
        let id = self.connection_id(args.meta.as_ref());
        let next = args
            .client_capabilities
            .meta
            .as_ref()
            .and_then(|meta| meta.get("fuigo/modelSwitchSummary"))
            == Some(&serde_json::Value::Bool(true));
        let relay = self
            .7
            .as_ref()
            .filter(|_| !self.3 || id == Some(crate::leader::server::RELAY_CONNECTION_ID));
        let relay_parent = relay.map(|relay| relay.lock().clone());
        let result = self.0.initialize(args).await.map_err(|e| self.fit(e))?;
        let mut connections = self.6.borrow_mut();
        if let Some(old) = connections.remove(&id) {
            old.lifetime.cancel();
        }
        if next {
            connections.insert(
                id,
                Rc::new(SwitchConnection {
                    lifetime: Arc::new(relay_parent.as_ref().unwrap_or(&self.5).child_token()),
                    transport: self.5.clone(),
                    requests: RefCell::default(),
                }),
            );
        }
        Ok(result)
    }
    async fn authenticate(
        &self,
        args: acp::AuthenticateRequest,
    ) -> acp::Result<acp::AuthenticateResponse> {
        let result = self.0.authenticate(args).await;
        if crate::auth::is_launch_run() {
            match &result {
                Ok(_) => self.1.set(false),
                Err(error)
                    if error
                        .data
                        .as_ref()
                        .is_some_and(|data| data["code"] == LAUNCH_CONFLICT) =>
                {
                    self.1.set(true)
                }
                Err(_) => {}
            }
        }
        result.map_err(|e| self.fit(e))
    }
    async fn logout(&self, args: acp::LogoutRequest) -> acp::Result<acp::LogoutResponse> {
        self.require_matching_launch_auth()?;
        self.0.logout(args).await.map_err(|e| self.fit(e))
    }
    async fn new_session(
        &self,
        args: acp::NewSessionRequest,
    ) -> acp::Result<acp::NewSessionResponse> {
        self.require_matching_launch_auth()?;
        self.0.new_session(args).await.map_err(|e| self.fit(e))
    }
    async fn prompt(&self, args: acp::PromptRequest) -> acp::Result<acp::PromptResponse> {
        self.require_matching_launch_auth()?;
        self.0.prompt(args).await.map_err(|e| self.fit(e))
    }
    async fn cancel(&self, args: acp::CancelNotification) -> acp::Result<()> {
        let result = if let Some(owner) = self.switch_connection(args.meta.as_ref()) {
            SWITCH_STOP.scope(owner, self.0.cancel(args)).await
        } else {
            self.0.cancel(args).await
        };
        result.map_err(|e| self.fit(e))
    }
    async fn load_session(
        &self,
        args: acp::LoadSessionRequest,
    ) -> acp::Result<acp::LoadSessionResponse> {
        self.require_matching_launch_auth()?;
        self.0.load_session(args).await.map_err(|e| self.fit(e))
    }
    async fn set_session_mode(
        &self,
        args: acp::SetSessionModeRequest,
    ) -> acp::Result<acp::SetSessionModeResponse> {
        self.require_matching_launch_auth()?;
        self.0.set_session_mode(args).await.map_err(|e| self.fit(e))
    }
    async fn set_session_model(
        &self,
        args: acp::SetSessionModelRequest,
    ) -> acp::Result<acp::SetSessionModelResponse> {
        self.require_matching_launch_auth()?;
        let result = if let Some(owner) = self.switch_connection(args.meta.as_ref()) {
            SWITCH_REQUEST
                .scope(
                    owner.request(&args.session_id),
                    self.0.set_session_model(args),
                )
                .await
        } else {
            self.0.set_session_model(args).await
        };
        result.map_err(|e| self.fit(e))
    }
    async fn set_session_config_option(
        &self,
        args: acp::SetSessionConfigOptionRequest,
    ) -> acp::Result<acp::SetSessionConfigOptionResponse> {
        self.require_matching_launch_auth()?;
        let result = if args.config_id.0.as_ref() == crate::agent::session_config::CONFIG_ID_MODEL
            && let Some(owner) = self.switch_connection(args.meta.as_ref())
        {
            SWITCH_REQUEST
                .scope(
                    owner.request(&args.session_id),
                    self.0.set_session_config_option(args),
                )
                .await
        } else {
            self.0.set_session_config_option(args).await
        };
        result.map_err(|e| self.fit(e))
    }
    async fn list_sessions(
        &self,
        args: acp::ListSessionsRequest,
    ) -> acp::Result<acp::ListSessionsResponse> {
        self.require_matching_launch_auth()?;
        self.0.list_sessions(args).await.map_err(|e| self.fit(e))
    }
    async fn fork_session(
        &self,
        args: acp::ForkSessionRequest,
    ) -> acp::Result<acp::ForkSessionResponse> {
        self.require_matching_launch_auth()?;
        self.0.fork_session(args).await.map_err(|e| self.fit(e))
    }
    async fn resume_session(
        &self,
        args: acp::ResumeSessionRequest,
    ) -> acp::Result<acp::ResumeSessionResponse> {
        self.require_matching_launch_auth()?;
        self.0.resume_session(args).await.map_err(|e| self.fit(e))
    }
    async fn close_session(
        &self,
        args: acp::CloseSessionRequest,
    ) -> acp::Result<acp::CloseSessionResponse> {
        self.0.close_session(args).await.map_err(|e| self.fit(e))
    }
    async fn ext_method(&self, args: acp::ExtRequest) -> acp::Result<acp::ExtResponse> {
        if !matches!(
            args.method.as_ref(),
            "fuigo/auth/info" | "fuigo/auth/cancel" | "fuigo/auth/check_subscription"
        ) {
            self.require_matching_launch_auth()?;
        }
        self.0.ext_method(args).await.map_err(|e| self.fit(e))
    }
    async fn ext_notification(&self, args: acp::ExtNotification) -> acp::Result<()> {
        self.require_matching_launch_auth()?;
        if self.3
            && args.method.as_ref() == crate::leader::protocol::InternalMethod::ClientGone.name()
            && let Ok(params) = serde_json::from_str::<serde_json::Value>(args.params.get())
            && let Some(id) = params["connectionId"].as_u64()
            && let Some(owner) = self.6.borrow().get(&Some(id))
        {
            owner.lifetime.cancel();
        }
        self.0.ext_notification(args).await.map_err(|e| self.fit(e))
    }
}

/// The agent side of an ACP connection, as every production transport builds it: `incoming` line-buffered,
/// `agent` wrapped in [`ScrubSentCredentials`], tasks spawned on the current `LocalSet`.
/// Returns the connection and its I/O future, as [`acp::AgentSideConnection::new`] does.
pub fn agent_side_connection<A>(
    agent: A,
    outgoing: impl futures::AsyncWrite + Unpin + 'static,
    incoming: impl futures::AsyncRead + Unpin + 'static,
) -> (
    acp::AgentSideConnection,
    impl std::future::Future<Output = acp::Result<()>>,
)
where
    A: acp::Agent + 'static,
{
    connect(ScrubSentCredentials::new(agent), outgoing, incoming)
}

/// [`agent_side_connection`] for the agent behind a leader ([`ScrubSentCredentials::behind_leader`]).
pub fn leader_agent_side_connection<A>(
    agent: A,
    outgoing: impl futures::AsyncWrite + Unpin + 'static,
    incoming: impl futures::AsyncRead + Unpin + 'static,
) -> (
    acp::AgentSideConnection,
    impl std::future::Future<Output = acp::Result<()>>,
)
where
    A: acp::Agent + 'static,
{
    connect(
        ScrubSentCredentials::behind_leader(agent),
        outgoing,
        incoming,
    )
}

pub(crate) fn connect<A: acp::Agent + 'static>(
    agent: ScrubSentCredentials<A>,
    outgoing: impl futures::AsyncWrite + Unpin + 'static,
    incoming: impl futures::AsyncRead + Unpin + 'static,
) -> (
    acp::AgentSideConnection,
    impl std::future::Future<Output = acp::Result<()>>,
) {
    let outgoing = FitPartialCost {
        inner: outgoing,
        wanted: (!agent.3).then(|| agent.4.clone()),
        transport: agent.5.clone(),
        fitted: None,
    };
    let guard = agent.5.clone().drop_guard();
    let reader = agent.5.clone().drop_guard();
    let incoming = LineBufferedRead::new(incoming, |fut| {
        tokio::task::spawn_local(async move {
            let _guard = reader;
            fut.await;
        });
    });
    let (connection, io) = acp::AgentSideConnection::new(agent, outgoing, incoming, |fut| {
        tokio::task::spawn_local(fut);
    });
    (connection, async move {
        let _guard = guard;
        io.await
    })
}

/// Writes one client ACP message onto the agent's `\n`-framed input (leader IPC and relay forwards, the in-process
/// leader, the agent-mode relay). A message whose body still holds a CR or LF is dropped with a warning: the agent's
/// [`LineBufferedRead`] would split it, and an inner line would reach the agent past the leader's id namespacing,
/// identity stamp and ownership checks, which only ever saw the whole payload. Clients send one compact line.
pub async fn write_client_line<W>(w: &mut W, msg: &str) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin + ?Sized,
{
    use tokio::io::AsyncWriteExt as _;
    let body = msg.trim_end_matches(['\r', '\n']);
    if body.contains(['\n', '\r']) {
        tracing::warn!(len = msg.len(), "dropped multi-line ACP payload");
        return Ok(());
    }
    // The agent's line reader errors on a line (with its `\n`) over the cap, which ends its input for every client.
    if body.len() >= fuigo_acp_lib::MAX_LINE_SIZE {
        tracing::warn!(len = msg.len(), "dropped over-long ACP payload");
        return Ok(());
    }
    w.write_all(body.as_bytes()).await?;
    w.write_all(b"\n").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn write_client_line_drops_embedded_line_breaks_and_keeps_single_lines() {
        let req = r#"{"jsonrpc":"2.0","id":7,"method":"session/prompt","params":{}}"#;
        for bad in [
            format!("junk\n{req}"),
            format!("junk\r{req}"),
            format!("junk\r\n{req}\n"),
            format!("{{\"a\":\n{req}\n}}"),
        ] {
            let mut out = Vec::new();
            write_client_line(&mut out, &bad).await.unwrap();
            assert!(out.is_empty(), "{bad:?} reached the agent as {out:?}");
        }
        for (good, framed) in [
            (req.to_string(), format!("{req}\n")),
            (format!("{req}\n"), format!("{req}\n")),
            (format!("{req}\r\n"), format!("{req}\n")),
        ] {
            let mut out = Vec::new();
            write_client_line(&mut out, &good).await.unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), framed);
        }
    }

    #[tokio::test]
    async fn write_client_line_drops_a_line_over_the_agent_line_cap() {
        let cap = fuigo_acp_lib::MAX_LINE_SIZE;
        let mut out = Vec::new();
        write_client_line(&mut out, &"a".repeat(cap)).await.unwrap();
        assert!(
            out.is_empty(),
            "cap+1 bytes with the newline reached the agent"
        );
        write_client_line(&mut out, &"a".repeat(cap - 1))
            .await
            .unwrap();
        assert_eq!(out.len(), cap);
    }

    /// No lock: these tests record unique values and assert only on them.
    #[test]
    fn the_message_and_the_human_detail_are_scrubbed_and_discriminators_are_not() {
        sent_credentials::record("p70b-unit-cred-0001");
        // A credential that happens to spell a discriminator must not rewrite it.
        sent_credentials::record("execution_budget_denied");
        let mut err = acp::Error::internal_error().data(serde_json::json!({
            "message": "API error (status 401): bad key p70b-unit-cred-0001",
            "code": "execution_budget_denied",
            "error_kind": "auth",
            "rule": "p70b-unit-cred-0001",
            "http_status": 401,
        }));
        err.message = "Unauthorized: p70b-unit-cred-0001".to_owned();
        let out = scrub_acp_error(err);
        assert_eq!(out.message, "Unauthorized: <redacted>");
        let data = out.data.expect("data kept");
        assert_eq!(
            data["message"],
            "API error (status 401): bad key <redacted>"
        );
        assert_eq!(data["code"], "execution_budget_denied");
        assert_eq!(data["error_kind"], "auth");
        assert_eq!(data["rule"], "p70b-unit-cred-0001");
        assert_eq!(data["http_status"], 401);
    }

    #[test]
    fn hold_details_are_scrubbed_on_live_and_replayed_failures() {
        use fuigo_sampler::SamplingErrorInfo;
        use fuigo_sampling_types::{SamplingError, error::UpstreamError};
        use serde_json::json;

        let echoed = "sample-hold-value";
        sent_credentials::record(echoed);
        let body = json!({"error": {"provider_specific_fields": {
            "code": echoed, "reason": echoed, "available_at": echoed,
            "retry_after_seconds": echoed, "resets_at": echoed
        }}});
        let mut upstream = UpstreamError::default().with_body(429, body.to_string().as_bytes());
        upstream.client_hold.hold_reason = Some(format!("hold {echoed}"));
        let info = SamplingErrorInfo::from(&SamplingError::Api {
            status: reqwest::StatusCode::TOO_MANY_REQUESTS,
            message: "busy".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: upstream,
        });
        let replay = serde_json::from_value(serde_json::to_value(&info).unwrap()).unwrap();
        for failure in [info, replay] {
            let data =
                crate::sampling::error::sampling_error_data("busy".into(), Some(429), &failure);
            let err = scrub_acp_error(acp::Error::internal_error().data(data));
            let data = err.data.unwrap();
            assert_eq!(
                data["response_headers"]["x-flux-hold-reason"],
                "hold <redacted>"
            );
            assert_eq!(
                data["body"]["provider_specific_fields"],
                json!({
                    "code": "<redacted>", "reason": "<redacted>", "available_at": "<redacted>",
                    "retry_after_seconds": "<redacted>", "resets_at": "<redacted>"
                })
            );
            assert_eq!(data["http_status"], 429);
        }
    }

    #[test]
    fn unavailable_model_data_keeps_its_wire_shape_after_scrubbing() {
        sent_credentials::record("sample-private-value");
        for reason in ["list_timeout", "not_allowed"] {
            let error = crate::acp_error::model_unavailable("sample-private-value", reason);
            let out = scrub_acp_error(error);
            assert!(out.message.contains("<redacted>"));
            let data = out.data.unwrap();
            assert_eq!(data["message"], out.message);
            assert_eq!(data.as_object().unwrap().len(), 6);
            assert_eq!(data["reason"], reason);
        }
    }

    #[test]
    fn a_bare_string_data_is_scrubbed() {
        sent_credentials::record("p70b-unit-cred-0003");
        let err = acp::Error::internal_error().data("upstream said p70b-unit-cred-0003");
        let out = scrub_acp_error(err);
        assert_eq!(
            out.data,
            Some(serde_json::json!("upstream said <redacted>"))
        );
    }

    #[test]
    fn an_error_without_a_credential_is_unchanged_but_for_its_verdicts() {
        sent_credentials::record("p70b-unit-cred-0002");
        let err = acp::Error::invalid_params().data(serde_json::json!({"message": "nothing here"}));
        let mut before = serde_json::to_value(&err).unwrap();
        let mut after = serde_json::to_value(scrub_acp_error(err)).unwrap();
        // P119: the verdicts are the only addition, and they carry nothing for text like this.
        let verdicts = after["data"].as_object_mut().unwrap().remove("verdicts");
        assert!(verdicts.is_some());
        before["data"].as_object_mut().unwrap();
        assert_eq!(after, before);
    }

    /// A stub inner agent whose every prompt fails with the over-cap 402 as the real agent builds it.
    struct OverCapAgent;

    #[async_trait::async_trait(?Send)]
    impl acp::Agent for OverCapAgent {
        async fn initialize(
            &self,
            _: acp::InitializeRequest,
        ) -> acp::Result<acp::InitializeResponse> {
            Ok(acp::InitializeResponse::new(acp::ProtocolVersion::V1))
        }
        async fn authenticate(
            &self,
            _: acp::AuthenticateRequest,
        ) -> acp::Result<acp::AuthenticateResponse> {
            Err(acp::Error::method_not_found())
        }
        async fn new_session(
            &self,
            _: acp::NewSessionRequest,
        ) -> acp::Result<acp::NewSessionResponse> {
            Err(acp::Error::method_not_found())
        }
        async fn prompt(&self, _: acp::PromptRequest) -> acp::Result<acp::PromptResponse> {
            Err(crate::sampling::error::over_cap_data_tests::over_cap_acp_error())
        }
        async fn cancel(&self, _: acp::CancelNotification) -> acp::Result<()> {
            Ok(())
        }
    }

    /// Over the production wiring, send a real JSON-RPC `initialize` with `client_capabilities`, then a prompt; return
    /// the prompt error's `data` as the client reads it (`verdicts` removed: another test may record a credential).
    async fn prompt_error_data_after_initialize(
        client_capabilities: Option<serde_json::Value>,
        behind_leader: bool,
    ) -> serde_json::Value {
        use tokio::io::AsyncBufReadExt as _;
        use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};
        tokio::task::LocalSet::new()
            .run_until(async move {
                let (client_end, agent_end) = tokio::io::duplex(1 << 16);
                let (agent_read, agent_write) = tokio::io::split(agent_end);
                let _conn = if behind_leader {
                    let (conn, io) = leader_agent_side_connection(
                        OverCapAgent,
                        agent_write.compat_write(),
                        agent_read.compat(),
                    );
                    tokio::task::spawn_local(io);
                    conn
                } else {
                    let (conn, io) = agent_side_connection(
                        OverCapAgent,
                        agent_write.compat_write(),
                        agent_read.compat(),
                    );
                    tokio::task::spawn_local(io);
                    conn
                };
                let (client_read, mut client_write) = tokio::io::split(client_end);
                let mut params = serde_json::json!({"protocolVersion": 1});
                if let Some(caps) = client_capabilities {
                    params["clientCapabilities"] = caps;
                }
                let initialize =
                    serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params});
                let prompt = serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt",
                    "params": {"sessionId": "s", "prompt": []}});
                let mut lines = tokio::io::BufReader::new(client_read).lines();
                write_client_line(&mut client_write, &initialize.to_string()).await.unwrap();
                write_client_line(&mut client_write, &prompt.to_string()).await.unwrap();
                loop {
                    let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                        .await
                        .expect("the agent answers")
                        .unwrap()
                        .expect("the agent's output stays open");
                    let mut json: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if json["id"] == 2 {
                        let mut data = json["error"]["data"].take();
                        data.as_object_mut().expect("typed error data").remove("verdicts");
                        return data;
                    }
                }
            })
            .await
    }

    #[tokio::test]
    async fn client_that_opts_in_to_over_cap_data_on_initialize_sees_both_keys() {
        let data = prompt_error_data_after_initialize(
            Some(serde_json::json!({"_meta": {"fuigo/overCapData": true}})),
            false,
        )
        .await;
        assert_eq!(
            data["response_headers"]["x-flux-hold-reason"],
            "monthly_cap_reached"
        );
        assert_eq!(
            data["body"]["provider_specific_fields"]["code"],
            "monthly_cap"
        );
    }

    #[tokio::test]
    async fn client_without_over_cap_opt_in_never_sees_new_keys() {
        let opted = prompt_error_data_after_initialize(
            Some(serde_json::json!({"_meta": {"fuigo/overCapData": true}})),
            false,
        )
        .await;
        let mut expected = opted.as_object().unwrap().clone();
        expected.remove("response_headers");
        expected.remove("body");
        let expected = serde_json::Value::Object(expected);
        assert!(
            expected["upstream"].is_object(),
            "premise: data.upstream kept: {expected}"
        );
        for caps in [
            None,
            Some(serde_json::json!({})),
            Some(serde_json::json!({"_meta": {}})),
            Some(serde_json::json!({"_meta": {"fuigo/overCapData": false}})),
        ] {
            let data = prompt_error_data_after_initialize(caps.clone(), false).await;
            assert_eq!(data, expected, "clientCapabilities {caps:?}");
        }
    }

    /// Behind a leader the agent passes the facts on whatever an `initialize` says: the leader fits them per client.
    #[tokio::test]
    async fn agent_behind_a_leader_keeps_over_cap_data_for_the_leader_to_fit() {
        let data = prompt_error_data_after_initialize(Some(serde_json::json!({})), true).await;
        assert_eq!(
            data["response_headers"]["x-flux-hold-reason"],
            "monthly_cap_reached"
        );
        assert!(data["body"].is_object());
    }
}
