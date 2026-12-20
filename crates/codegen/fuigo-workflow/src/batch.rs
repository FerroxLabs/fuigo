//! A turn-local Rhai program with a bounded bridge to the session's tool gates.
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use rhai::{Dynamic, EvalAltResult, Position};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::engine::{
    ScriptResult, WorkflowRunParams, block_on, limited_engine, map_to_value, reply_or_host_closed,
    runtime_error, termination_value, value_to_dynamic,
};

pub const MAX_CALLS: usize = 50;
pub const MAX_DURATION: Duration = Duration::from_secs(10 * 60);
pub const TIMEOUT: &str = "Code Mode exceeded its wall-clock limit";

#[derive(Clone, Debug)]
pub struct BatchDeadline(watch::Sender<(Instant, Option<Instant>)>);

impl BatchDeadline {
    pub fn new(duration: Duration) -> Self {
        Self(watch::Sender::new((
            Instant::now() + duration.min(MAX_DURATION),
            None,
        )))
    }

    pub fn permission_wait(&self, waiting: bool) {
        self.0.send_modify(|(deadline, paused_at)| {
            if waiting {
                *paused_at = Some(Instant::now());
            } else if let Some(start) = paused_at.take() {
                *deadline += start.elapsed();
            }
        });
    }

    pub fn elapsed(&self) -> bool {
        let (deadline, paused_at) = *self.0.borrow();
        paused_at.unwrap_or_else(Instant::now) >= deadline
    }

    pub async fn expired(&self) {
        let mut clock = self.0.subscribe();
        loop {
            let (deadline, paused_at) = *clock.borrow_and_update();
            if let Some(paused_at) = paused_at {
                if paused_at >= deadline {
                    return;
                }
                let _ = clock.changed().await;
            } else {
                tokio::select! {
                    biased;
                    _ = clock.changed() => {}
                    _ = tokio::time::sleep_until(deadline) => return,
                }
            }
        }
    }
}

pub struct BatchLimits {
    pub max_calls: usize,
    pub deadline: BatchDeadline,
    pub max_output_bytes: usize,
}

pub struct BatchToolCall {
    pub name: String,
    pub args: Value,
}

pub struct BatchHostRequest {
    pub calls: Vec<BatchToolCall>,
    pub reply: oneshot::Sender<Vec<Result<String, String>>>,
}

/// Runs on a Tokio blocking thread. The session owns tool dispatch and the read-only classification.
pub fn run_batch_script(
    script: &str,
    limits: BatchLimits,
    host: mpsc::Sender<BatchHostRequest>,
) -> Result<Value, String> {
    let mut engine = limited_engine(WorkflowRunParams::DEFAULT_MAX_OPS);
    // Keep script output off the protocol stream, including implicit Rhai print/debug.
    engine.on_print(|_| {});
    engine.on_debug(|_, _, _| {});
    engine.register_fn("log", |message: rhai::ImmutableString| {
        tracing::debug!(target: "fuigo_workflow::script", "{message}");
    });
    let deadline = limits.deadline.clone();
    let cancel = host.clone();
    engine.on_progress(move |_| {
        if deadline.elapsed() {
            Some(Dynamic::from(TIMEOUT.to_owned()))
        } else {
            cancel
                .is_closed()
                .then(|| Dynamic::from("Code Mode host stopped".to_owned()))
        }
    });
    let used = Cell::new(0);
    let call = Rc::new(
        move |calls: Vec<BatchToolCall>| -> ScriptResult<rhai::Array> {
            let total = used.get() + calls.len();
            let maximum = limits.max_calls.min(MAX_CALLS);
            if total > maximum {
                return Err(terminate(format!(
                    "Code Mode exceeded {maximum} inner calls"
                )));
            }
            used.set(total);
            if calls.is_empty() {
                return Ok(Vec::new());
            }
            let (reply, mut rx) = oneshot::channel();
            let results = block_on(async {
                tokio::select! {
                    biased;
                    _ = limits.deadline.expired() => Err(terminate(TIMEOUT)),
                    result = async {
                        host.send(BatchHostRequest { calls, reply }).await.ok()?;
                        reply_or_host_closed(&mut rx, host.closed()).await?.ok()
                    } => result.ok_or_else(|| terminate("Code Mode host stopped")),
                }
            })?;

            results
                .into_iter()
                .map(|result| {
                    let value = match result {
                        Ok(output) => json!({"ok": true, "output": output, "error": null}),
                        Err(error) => json!({"ok": false, "output": null, "error": error}),
                    };
                    value_to_dynamic(&value)
                })
                .collect()
        },
    );
    let single = Rc::clone(&call);
    engine.register_fn(
        "tool",
        move |name: rhai::ImmutableString, args: rhai::Map| -> ScriptResult<Dynamic> {
            single(vec![BatchToolCall {
                name: name.to_string(),
                args: map_to_value(args)?,
            }])?
            .pop()
            .ok_or_else(|| terminate("Code Mode host omitted a result"))
        },
    );
    engine.register_fn(
        "tools",
        move |entries: rhai::Array| -> ScriptResult<rhai::Array> {
            if entries.len() > MAX_CALLS {
                return Err(terminate(format!(
                    "Code Mode exceeded {MAX_CALLS} inner calls"
                )));
            }
            let calls = entries
                .into_iter()
                .map(|entry| {
                    let shape =
                        || runtime_error("tools() expects an array of [name, args_map] pairs");
                    let pair = entry.try_cast::<rhai::Array>().ok_or_else(shape)?;
                    let [name, args]: [Dynamic; 2] = pair.try_into().map_err(|_| shape())?;
                    Ok(BatchToolCall {
                        name: name
                            .try_cast::<rhai::ImmutableString>()
                            .ok_or_else(shape)?
                            .to_string(),
                        args: map_to_value(args.try_cast::<rhai::Map>().ok_or_else(shape)?)?,
                    })
                })
                .collect::<ScriptResult<Vec<_>>>()?;
            call(calls)
        },
    );

    let value = engine.eval::<Dynamic>(script).map_err(|error| {
        termination_value(&error)
            .and_then(|value| value.clone().try_cast::<rhai::ImmutableString>())
            .map(|value| value.to_string())
            .unwrap_or_else(|| script_error(&error))
    })?;
    let result: Value = rhai::serde::from_dynamic(&value).map_err(|error| error.to_string())?;
    if result.to_string().len() > limits.max_output_bytes {
        return Err("Code Mode result exceeds the tool-output cap".into());
    }
    Ok(result)
}

/// A parse failure never ran the script, so say so plainly, quote where, and point escape errors at raw strings.
fn script_error(error: &EvalAltResult) -> String {
    let EvalAltResult::ErrorParsing(parse, position) = error else {
        return crate::with_rhai_hint(error.to_string());
    };
    let mut text = format!("Code Mode script syntax error at {position}: {parse}");
    if matches!(
        parse,
        rhai::ParseErrorType::BadInput(rhai::LexError::MalformedEscapeSequence(_))
    ) {
        text.push_str("\nhint: write regexes and backslash paths as raw strings, #\"...\"#.");
    }
    crate::with_rhai_hint(text)
}

fn terminate(message: impl Into<String>) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorTerminated(
        Dynamic::from(message.into()),
        Position::NONE,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> BatchLimits {
        BatchLimits {
            max_calls: MAX_CALLS,
            deadline: BatchDeadline::new(Duration::from_secs(5)),
            max_output_bytes: 64,
        }
    }

    async fn run(
        script: &'static str,
        limits: BatchLimits,
        mut host: impl FnMut(BatchHostRequest),
    ) -> Result<Value, String> {
        let (tx, mut rx) = mpsc::channel(1);
        let script = tokio::task::spawn_blocking(move || run_batch_script(script, limits, tx));
        while let Some(request) = rx.recv().await {
            host(request);
        }
        script.await.unwrap()
    }

    #[tokio::test]
    async fn only_tool_tools_and_log_can_reach_the_host() {
        for script in [
            r#"agent("no")"#,
            r#"eval("40 + 2")"#,
            r#"read_file("no")"#,
            r#"write_file("no", "no")"#,
            r#"import "foo" as foo;"#,
        ] {
            assert!(
                run(script, limits(), |_| panic!("unexpected host access"))
                    .await
                    .is_err()
            );
        }
        let result = run(
            r#"log("check"); let r = tool("read", #{ path: "x" });
               let rs = tools([["read", #{ path: "y" }], ["missing", #{}]]);
               [r.output, rs[0].output, rs[1].ok, rs[1].error]"#,
            limits(),
            |request| {
                let values = request
                    .calls
                    .into_iter()
                    .map(|call| {
                        if call.name == "read" {
                            Ok(call.args["path"].as_str().unwrap().to_owned())
                        } else {
                            Err("missing".into())
                        }
                    })
                    .collect();
                request.reply.send(values).unwrap();
            },
        )
        .await
        .unwrap();
        assert_eq!(result, json!(["x", "y", false, "missing"]));
    }

    #[tokio::test]
    async fn call_cap_is_shared_and_cannot_be_caught() {
        let mut count = 0;
        let error = run(
            r#"for n in 0..49 { tool("read", #{}); }
               try { tools([["read", #{}], ["read", #{}]]); } catch { tool("read", #{}); }"#,
            limits(),
            |request| {
                count += request.calls.len();
                request.reply.send(vec![Ok("".into())]).unwrap();
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("50 inner calls"), "{error}");
        assert_eq!(count, 49);
    }

    #[tokio::test]
    async fn timeout_covers_running_script_and_host_wait() {
        for script in ["loop {}", r#"tool("read", #{})"#] {
            let mut stalled = None;
            let error = run(
                script,
                BatchLimits {
                    deadline: BatchDeadline::new(Duration::from_millis(100)),
                    ..limits()
                },
                |request| stalled = Some(request.reply),
            )
            .await
            .unwrap_err();
            assert!(error.contains(TIMEOUT), "{error}");
        }
    }

    #[tokio::test]
    async fn a_syntax_error_says_so_and_escape_errors_point_to_raw_strings() {
        let refuse = |_| panic!("unexpected host access");
        let escape = run(r#"let re = "\."; re"#, limits(), refuse)
            .await
            .unwrap_err();
        assert!(
            escape.starts_with("Code Mode script syntax error at line 1, position"),
            "{escape}"
        );
        assert!(escape.contains("raw strings, #\"...\"#"), "{escape}");
        let plain = run("let x = ;", limits(), refuse).await.unwrap_err();
        assert!(
            plain.starts_with("Code Mode script syntax error at line 1, position"),
            "{plain}"
        );
        assert!(!plain.contains("raw string"), "{plain}");
        let raw = run(r##"#"\."#"##, limits(), refuse).await.unwrap();
        assert_eq!(raw, json!("\\."));
        let reserved = run("let shared = 1;", limits(), refuse).await.unwrap_err();
        assert!(
            reserved.contains("syntax error") && reserved.contains("hint:"),
            "{reserved}"
        );
    }

    #[tokio::test]
    async fn both_sleep_overloads_are_refused() {
        for script in ["sleep(0)", "sleep(0.01)"] {
            let error = run(script, limits(), |_| panic!("unexpected host access"))
                .await
                .unwrap_err();
            assert!(error.contains("sleep() is unavailable"), "{error}");
        }
    }

    #[tokio::test]
    async fn dropping_the_host_interrupts_a_running_engine() {
        let (tx, mut rx) = mpsc::channel(1);
        let engine = tokio::task::spawn_blocking(move || {
            run_batch_script(r#"tool("read", #{}); loop {}"#, limits(), tx)
        });
        rx.recv()
            .await
            .unwrap()
            .reply
            .send(vec![Ok("".into())])
            .unwrap();
        drop(rx);
        let error = tokio::time::timeout(Duration::from_secs(1), engine)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(error.contains("host stopped"), "{error}");
    }

    #[tokio::test]
    async fn output_cap_counts_serialized_bytes() {
        let result = run(
            r#""港""#,
            BatchLimits {
                max_output_bytes: 5,
                ..limits()
            },
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(result, json!("港"));
        let error = run(
            r#""港""#,
            BatchLimits {
                max_output_bytes: 4,
                ..limits()
            },
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(error.contains("tool-output cap"));
    }
}
