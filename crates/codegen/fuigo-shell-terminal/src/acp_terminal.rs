use agent_client_protocol as acp;
use fuigo_acp_lib::AcpAgentGatewaySender as GatewaySender;

use super::runner::{AsyncTerminalRunner, TerminalError, TerminalRunRequest, TerminalRunResult};

/// How long one kill, output or release request to the client may take. A client that never answers must not hold the
/// turn, and must not stop the terminal being released.
pub(crate) const CLIENT_CALL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

pub struct AcpTerminalRunner {
    pub gateway: GatewaySender,
    pub session_id: acp::SessionId,
}

#[async_trait::async_trait]
// Terminal release on cancel is handled by kill_and_release_all_for_session() in cancel_running_task() (see acp_session.rs)
impl AsyncTerminalRunner for AcpTerminalRunner {
    async fn run(&self, request: TerminalRunRequest) -> Result<TerminalRunResult, TerminalError> {
        let session_id = self.session_id.clone();
        // On Windows the ACP client spawns with its own shell; sending the raw command avoids the /bin/bash dependency
        #[cfg(unix)]
        let command = {
            let quoted =
                shlex::try_quote(&request.command).map_err(|_| TerminalError::CommandNotQuoted)?;
            format!("{} -lc {}", super::default_shell_path(), quoted)
        };
        #[cfg(not(unix))]
        let command = request.command.clone();
        let create_res = self
            .gateway
            .send_request(
                acp::CreateTerminalRequest::new(session_id.clone(), command)
                    .args(vec![])
                    // u37: on Windows, the `PATH` the classifier judged (see `client_terminal_env`). A command the
                    // user typed (bash mode) is not judged, as the local runner's counterpart does not judge it.
                    .env(
                        fuigo_tools::sandbox_launch::client_terminal_env(request.env)
                            .into_iter()
                            .map(|(name, value)| acp::EnvVariable::new(name, value))
                            .collect::<Vec<_>>(),
                    )
                    .cwd(Some(request.cwd.to_path_buf()))
                    .output_byte_limit(Some(request.output_byte_limit as u64)),
            )
            .await
            .map_err(|e| TerminalError::Other(e.to_string()))?;

        // notify the client about the terminal
        let notification = acp::SessionNotification::new(
            session_id.clone(),
            acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
                request.tool_call_id.clone(),
                acp::ToolCallUpdateFields::new()
                    .status(Some(acp::ToolCallStatus::InProgress))
                    .content(Some(vec![acp::ToolCallContent::Terminal(
                        acp::Terminal::new(create_res.terminal_id.clone()),
                    )])),
            )),
        );
        let _ = self.gateway.send_request(notification).await;

        let result = tokio::time::timeout(
            request.timeout,
            self.gateway
                .send_request(acp::WaitForTerminalExitRequest::new(
                    session_id.clone(),
                    create_res.terminal_id.clone(),
                )),
        )
        .await;

        let outcome = async {
            let timed_out = match result {
                Ok(Ok(_)) => false,
                Ok(Err(e)) => return Err(TerminalError::Other(e.to_string())),
                Err(_) => {
                    // The wait timed out, so kill the command
                    let _ = tokio::time::timeout(
                        CLIENT_CALL_DEADLINE,
                        self.gateway.send_request(acp::KillTerminalRequest::new(
                            session_id.clone(),
                            create_res.terminal_id.clone(),
                        )),
                    )
                    .await;
                    true
                }
            };
            let output = tokio::time::timeout(
                CLIENT_CALL_DEADLINE,
                self.gateway.send_request(acp::TerminalOutputRequest::new(
                    session_id.clone(),
                    create_res.terminal_id.clone(),
                )),
            )
            .await
            .map_err(|_| {
                TerminalError::Other("the client did not return the terminal output".into())
            })?
            .map_err(|e| TerminalError::Other(e.to_string()))?;
            Ok((timed_out, output))
        }
        .await;

        // Whatever happened above, the terminal is released.
        let _ = tokio::time::timeout(
            CLIENT_CALL_DEADLINE,
            self.gateway.send_request(acp::ReleaseTerminalRequest::new(
                session_id,
                create_res.terminal_id,
            )),
        )
        .await;
        let (timed_out, output) = outcome?;

        let exit_status = output.exit_status.clone();
        let combined_output = output.output;
        let truncated = output.truncated;

        let exit_code = exit_status
            .as_ref()
            .and_then(|e| e.exit_code.map(|v| v as i32));
        let signal = exit_status.and_then(|e| e.signal);

        Ok(TerminalRunResult {
            combined_output,
            exit_code,
            truncated,
            signal,
            timed_out,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A client whose wait for the terminal fails: the runner still releases the terminal it created.
    #[tokio::test]
    async fn a_failed_wait_still_releases_the_terminal() {
        use fuigo_acp_lib::AcpClientMessage;
        let sent: Arc<Mutex<Vec<&'static str>>> = Arc::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let log = Arc::clone(&sent);
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                match msg {
                    AcpClientMessage::CreateTerminal(args) => {
                        let _ = args
                            .response_tx
                            .send(Ok(acp::CreateTerminalResponse::new("term-1")));
                    }
                    AcpClientMessage::WaitForTerminalExit(args) => {
                        log.lock().unwrap().push("wait");
                        let _ = args
                            .response_tx
                            .send(Err(fuigo_acp_lib::acp_internal_error("client went away")));
                    }
                    AcpClientMessage::ReleaseTerminal(args) => {
                        log.lock().unwrap().push("release");
                        let _ = args
                            .response_tx
                            .send(Ok(acp::ReleaseTerminalResponse::new()));
                    }
                    _ => {}
                }
            }
        });
        let runner = AcpTerminalRunner {
            gateway: GatewaySender::new(tx),
            session_id: acp::SessionId::new("s"),
        };
        let request = TerminalRunRequest {
            tool_call_id: acp::ToolCallId::new("tc"),
            command: "true".to_string(),
            cwd: fuigo_paths::AbsPathBuf::new(std::env::temp_dir()).unwrap(),
            env: std::collections::HashMap::new(),
            timeout: std::time::Duration::from_secs(30),
            output_byte_limit: 1024,
            stream: false,
            output_log: None,
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), runner.run(request))
            .await
            .expect("the runner hung");
        assert!(result.is_err());
        assert_eq!(*sent.lock().unwrap(), vec!["wait", "release"]);
    }
}
