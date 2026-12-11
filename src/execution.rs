//! The parent side: runs one execution in a fresh `sistem-jedan --worker` process and answers its
//! `system1.decide` calls, speaking Ibex's NDJSON worker protocol.
//!
//! Every worker message is untrusted. The parent checks the tool name, call budget, call IDs and
//! message size itself, keeps credentials and the Decisions API client to itself, and enforces
//! one deadline over the whole execution.

use std::collections::{HashMap, HashSet};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::codec::{FramedRead, LinesCodec, LinesCodecError};
use tokio_util::sync::CancellationToken;

use crate::decisions::{self, Client, Request};

pub(super) const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
pub(super) const FUEL_BUDGET: u64 = 1_000_000_000;
pub(super) const MAX_RESULT_BYTES: usize = 1024 * 1024;
pub(super) const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub(super) const DECIDE: &str = "system1.decide";
const MAX_MESSAGE_BYTES: usize = 8 * 1024;
const MAX_STDERR_BYTES: u64 = 4 * 1024;
const RUN_ID: &str = "execute";

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("execution exceeded the {}ms deadline", .0.as_millis())]
    Timeout(Duration),
    #[error("execution cancelled")]
    Cancelled,
    #[error("{0}")]
    Script(String),
    #[error("no value returned; use `return`")]
    MissingReturn,
    #[error("result is not JSON-serializable: {0}")]
    Unserializable(String),
    #[error("serialized result exceeds {MAX_RESULT_BYTES} bytes")]
    ResultTooLarge,
    #[error("failed to start worker: {0}")]
    Spawn(std::io::Error),
    #[error("worker I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("worker message exceeds {MAX_FRAME_BYTES} bytes")]
    FrameTooLarge,
    #[error("worker protocol violation: {0}")]
    Protocol(String),
    #[error("execution supervisor failed: {0}")]
    Supervisor(tokio::task::JoinError),
    #[error("worker exited unexpectedly ({status}){stderr}")]
    Exited { status: String, stderr: String },
}

/// The worker messages the parent accepts. Anything else is a protocol violation.
#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Message {
    InitToolsResult {
        ok: bool,
        tool_count: u64,
    },
    ToolCall {
        run_id: String,
        call_id: u64,
        run_generation: u64,
        tool: String,
        args: Value,
    },
    CancelTool {
        run_id: String,
        call_id: u64,
    },
    RunResult {
        run_id: String,
        ok: bool,
        #[serde(default, deserialize_with = "present")]
        result: Option<Value>,
        result_summary: Option<String>,
        error: Option<RunError>,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Deserialize)]
struct RunError {
    kind: String,
    message: String,
}

/// A completed `system1.decide` call, ready to send back to the worker.
struct Reply {
    call_id: u64,
    run_generation: u64,
    outcome: Result<decisions::Response, decisions::Error>,
}

/// Runs `code` in a fresh worker process under a single deadline of `timeout`.
///
/// Returns only after every inference task has been cancelled and joined and the worker has
/// been killed and reaped.
pub(super) async fn run(
    code: &str,
    timeout: Duration,
    client: &Arc<Client>,
    cancellation: &CancellationToken,
) -> Result<Value, Error> {
    let deadline = Instant::now() + timeout;
    let mut child = Command::new(std::env::current_exe().map_err(Error::Spawn)?)
        .arg("--worker")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(Error::Spawn)?;
    let mut tasks = JoinSet::new();
    let outcome = tokio::select! {
        outcome = tokio::time::timeout_at(deadline, drive(&mut child, code, deadline, timeout, client, &mut tasks)) => {
            outcome.unwrap_or(Err(Error::Timeout(timeout)))
        }
        () = cancellation.cancelled() => Err(Error::Cancelled),
    };
    tasks.shutdown().await;
    let _ = child.start_kill();
    let status = child.wait().await;
    match outcome {
        Err(Error::Exited { .. }) => Err(exited(&mut child, status).await),
        outcome => outcome,
    }
}

/// Starts the worker's session, submits the run and serves its tool calls until it reports.
async fn drive(
    child: &mut Child,
    code: &str,
    deadline: Instant,
    timeout: Duration,
    client: &Arc<Client>,
    tasks: &mut JoinSet<Reply>,
) -> Result<Value, Error> {
    let mut stdin = child.stdin.take().expect("worker stdin is piped");
    let mut frames = FramedRead::new(
        child.stdout.take().expect("worker stdout is piped"),
        LinesCodec::new_with_max_length(MAX_FRAME_BYTES),
    );

    start(&mut stdin, &mut frames, code, deadline).await?;

    let mut calls: u32 = 0;
    let mut seen: HashSet<u64> = HashSet::new();
    let mut pending: HashMap<u64, AbortHandle> = HashMap::new();
    loop {
        let message = tokio::select! {
            message = receive(&mut frames) => message?,
            Some(reply) = tasks.join_next() => {
                let Ok(reply) = reply else { continue };
                if pending.remove(&reply.call_id).is_some() {
                    send(&mut stdin, &tool_result(reply)).await?;
                }
                continue;
            }
        };
        match message {
            Message::ToolCall {
                run_id,
                call_id,
                run_generation,
                tool,
                args,
            } => {
                check_run(&run_id)?;
                if tool != DECIDE {
                    return Err(Error::Protocol(truncate(format!(
                        "call to unknown tool {tool:?}"
                    ))));
                }
                calls += 1;
                if calls > decisions::MAX_CALLS {
                    return Err(Error::Protocol(format!(
                        "more than {} decide() calls",
                        decisions::MAX_CALLS
                    )));
                }
                if !seen.insert(call_id) {
                    return Err(Error::Protocol(format!("duplicate call ID {call_id}")));
                }
                let client = Arc::clone(client);
                let handle = tasks.spawn(async move {
                    Reply {
                        call_id,
                        run_generation,
                        outcome: decide(&client, &args).await,
                    }
                });
                pending.insert(call_id, handle);
            }
            Message::CancelTool { run_id, call_id } => {
                check_run(&run_id)?;
                if let Some(handle) = pending.remove(&call_id) {
                    handle.abort();
                }
            }
            Message::RunResult {
                run_id,
                ok,
                result,
                result_summary,
                error,
            } => {
                check_run(&run_id)?;
                return finish(ok, result, result_summary, error, timeout);
            }
            Message::Error { code, message } => {
                return Err(Error::Protocol(truncate(format!("{code}: {message}"))));
            }
            Message::InitToolsResult { .. } => {
                return Err(Error::Protocol("unexpected initToolsResult".to_owned()));
            }
        }
    }
}

/// Registers `system1.decide` as the worker's only tool and submits the run.
async fn start(
    stdin: &mut ChildStdin,
    frames: &mut FramedRead<ChildStdout, LinesCodec>,
    code: &str,
    deadline: Instant,
) -> Result<(), Error> {
    send(
        stdin,
        &json!({
            "type": "initTools",
            "id": "init",
            "tools": [{
                "name": DECIDE,
                "description": "Ask the Decisions API questions about a state.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"state": {}, "questions": {"type": "object"}},
                    "required": ["state", "questions"],
                },
                "maxCallsPerTask": decisions::MAX_CALLS,
            }],
        }),
    )
    .await?;
    match receive(frames).await? {
        Message::InitToolsResult {
            ok: true,
            tool_count: 1,
        } => {}
        Message::Error { code, message } => {
            return Err(Error::Protocol(truncate(format!(
                "initTools failed: {code}: {message}"
            ))));
        }
        _ => return Err(Error::Protocol("unexpected reply to initTools".to_owned())),
    }

    let remaining = deadline.saturating_duration_since(Instant::now());
    send(
        stdin,
        &json!({
            "type": "run",
            "id": RUN_ID,
            "code": code,
            "filename": "execute.ts",
            "fuelBudget": FUEL_BUDGET,
            "timeoutMs": u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX).max(1),
            "grant": [DECIDE],
        }),
    )
    .await
}

async fn decide(client: &Client, args: &Value) -> Result<decisions::Response, decisions::Error> {
    let input = serde_json::to_string(args)
        .map_err(|error| decisions::Error::Request(error.to_string()))?;
    if input.len() > decisions::MAX_INPUT_BYTES {
        return Err(decisions::Error::InputTooLarge);
    }
    client.decide(&Request::parse(&input)?).await
}

fn tool_result(reply: Reply) -> Value {
    let mut message = json!({
        "type": "toolResult",
        "runId": RUN_ID,
        "callId": reply.call_id,
        "runGeneration": reply.run_generation,
    });
    let fields = match reply.outcome {
        Ok(response) => json!({"ok": true, "result": response}),
        Err(error) => json!({"ok": false, "error": truncate(format!("{DECIDE}: {error}"))}),
    };
    if let (Value::Object(message), Value::Object(fields)) = (&mut message, fields) {
        message.extend(fields);
    }
    message
}

fn finish(
    ok: bool,
    result: Option<Value>,
    summary: Option<String>,
    error: Option<RunError>,
    timeout: Duration,
) -> Result<Value, Error> {
    if let Some(error) = error {
        return Err(match error.kind.as_str() {
            "deadline_exceeded" => Error::Timeout(timeout),
            _ => Error::Script(truncate(error.message)),
        });
    }
    if !ok {
        return Err(Error::Protocol("failed run without an error".to_owned()));
    }
    let summary = summary.unwrap_or_default();
    if summary == "undefined" {
        return Err(Error::MissingReturn);
    }
    let Some(result) = result else {
        return Err(Error::Unserializable(truncate(summary)));
    };
    if serde_json::to_string(&result).map_or(true, |json| json.len() > MAX_RESULT_BYTES) {
        return Err(Error::ResultTooLarge);
    }
    Ok(result)
}

/// Deserializes a field that is present, keeping an explicit `null` as `Some(Value::Null)`.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

fn check_run(run_id: &str) -> Result<(), Error> {
    if run_id == RUN_ID {
        Ok(())
    } else {
        Err(Error::Protocol(truncate(format!(
            "unknown run ID {run_id:?}"
        ))))
    }
}

async fn send(stdin: &mut ChildStdin, message: &Value) -> Result<(), Error> {
    let mut line =
        serde_json::to_vec(message).map_err(|error| Error::Protocol(error.to_string()))?;
    line.push(b'\n');
    stdin.write_all(&line).await?;
    stdin.flush().await?;
    Ok(())
}

async fn receive(frames: &mut FramedRead<ChildStdout, LinesCodec>) -> Result<Message, Error> {
    match frames.next().await {
        None => Err(Error::Exited {
            status: String::new(),
            stderr: String::new(),
        }),
        Some(Err(LinesCodecError::MaxLineLengthExceeded)) => Err(Error::FrameTooLarge),
        Some(Err(LinesCodecError::Io(error))) => Err(Error::Io(error)),
        Some(Ok(line)) => parse(&line),
    }
}

fn parse(line: &str) -> Result<Message, Error> {
    serde_json::from_str(line).map_err(|error| Error::Protocol(truncate(error.to_string())))
}

/// Describes a worker that exited on its own, with the start of what it wrote to stderr.
async fn exited(child: &mut Child, status: std::io::Result<ExitStatus>) -> Error {
    let mut stderr = Vec::new();
    if let Some(pipe) = child.stderr.take() {
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            pipe.take(MAX_STDERR_BYTES).read_to_end(&mut stderr),
        )
        .await;
    }
    let stderr = String::from_utf8_lossy(&stderr);
    let stderr = stderr.trim();
    Error::Exited {
        status: status.map_or_else(|error| error.to_string(), |status| status.to_string()),
        stderr: if stderr.is_empty() {
            String::new()
        } else {
            truncate(format!(": {stderr}"))
        },
    }
}

fn truncate(mut message: String) -> String {
    if message.len() > MAX_MESSAGE_BYTES {
        message.truncate(message.floor_char_boundary(MAX_MESSAGE_BYTES));
        message.push_str("… [truncated]");
    }
    message
}
