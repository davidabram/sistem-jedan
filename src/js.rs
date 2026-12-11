use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ibex_agent::{
    AgentSandbox, AgentSandboxConfig, AsyncCallError, AsyncCallReply, AsyncCallRequest,
    AsyncReplySender, AsyncReturnPayload, ChannelAsyncHost, JsonValue, ToolMeta, ToolRegistry,
    TurnOptions,
};
use ibex_vm::InterruptHandle;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use crate::decisions::{self, Client, Request};

pub(super) const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
pub(super) const FUEL_BUDGET: u64 = 1_000_000_000;
pub(super) const MAX_RESULT_BYTES: usize = 1024 * 1024;
const MAX_MESSAGE_BYTES: usize = 8 * 1024;
const DECIDE: &str = "system1.decide";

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
    #[error("sandbox error: {0}")]
    Sandbox(String),
}

/// Runs `code` to completion on the calling thread, which must not be a Tokio worker.
pub(super) fn run(
    code: &str,
    timeout: Duration,
    client: Arc<Client>,
    cancellation: &CancellationToken,
    runtime: &Handle,
) -> Result<serde_json::Value, Error> {
    let sandbox = AgentSandbox::new(registry()?, config(timeout))
        .map_err(|error| Error::Sandbox(error.to_string()))?;
    let interrupt = InterruptHandle::new();
    let calls = cancellation.child_token();
    let watcher = runtime.spawn({
        let interrupt = interrupt.clone();
        let calls = calls.clone();
        async move {
            calls.cancelled().await;
            interrupt.request_abort();
        }
    });
    let mut host = ChannelAsyncHost::new({
        let calls = calls.clone();
        let runtime = runtime.clone();
        move |request, sender| {
            runtime.spawn(decide(Arc::clone(&client), request, sender, calls.clone()));
        }
    });
    let report = sandbox.eval_with_options(
        code,
        "execute.ts",
        TurnOptions {
            interrupt: Some(interrupt),
            async_host: Some(&mut host),
            ..TurnOptions::default()
        },
    );
    calls.cancel();
    watcher.abort();
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if let Some(error) = report.error {
        return Err(match error.kind.as_str() {
            "deadline_exceeded" => Error::Timeout(timeout),
            _ => Error::Script(truncate(error.message)),
        });
    }
    let summary = report.result_summary.unwrap_or_default();
    if summary == "undefined" {
        return Err(Error::MissingReturn);
    }
    let Some(result) = report.result_json else {
        return Err(Error::Unserializable(truncate(summary)));
    };
    let json = result.to_json_string();
    if json.len() > MAX_RESULT_BYTES {
        return Err(Error::ResultTooLarge);
    }
    serde_json::from_str(&json).map_err(|error| Error::Unserializable(error.to_string()))
}

fn config(timeout: Duration) -> AgentSandboxConfig {
    AgentSandboxConfig {
        max_heap_bytes: MEMORY_LIMIT,
        fuel_budget: FUEL_BUDGET,
        timeout: Some(timeout),
        initial_now_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or(i64::MAX)),
        seed: RandomState::new().build_hasher().finish(),
        enable_virtual_timers: false,
        is_typescript: true,
        hardened_va_cage: true,
        ..AgentSandboxConfig::default()
    }
}

fn registry() -> Result<ToolRegistry, Error> {
    let schema = JsonValue::parse(
        r#"{"type":"object","properties":{"state":{},"questions":{"type":"object"}},"required":["state","questions"]}"#,
    )
    .map_err(Error::Sandbox)?;
    let mut meta = ToolMeta::new(
        DECIDE,
        "Ask the Decisions API questions about a state.",
        schema,
    );
    meta.max_calls_per_task = Some(decisions::MAX_CALLS);
    let mut registry = ToolRegistry::new();
    registry.register_async(meta).map_err(Error::Sandbox)?;
    Ok(registry)
}

async fn decide(
    client: Arc<Client>,
    request: AsyncCallRequest,
    sender: AsyncReplySender,
    calls: CancellationToken,
) {
    let outcome = calls
        .run_until_cancelled(async {
            let input = request.args.to_json_string();
            if input.len() > decisions::MAX_INPUT_BYTES {
                return Err(decisions::Error::InputTooLarge.to_string());
            }
            let response = async { client.decide(&Request::parse(&input)?).await }
                .await
                .map_err(|error| error.to_string())?;
            let output = serde_json::to_string(&response).map_err(|error| error.to_string())?;
            JsonValue::parse(&output)
        })
        .await;
    let Some(outcome) = outcome else { return };
    sender.send(AsyncCallReply {
        call_id: request.call_id,
        run_generation: request.run_generation,
        outcome: outcome
            .map(AsyncReturnPayload::Json)
            .map_err(|message| AsyncCallError {
                message: truncate(format!("{DECIDE}: {message}")),
                cap_denied_reason: None,
            }),
        taint_bits: 0,
    });
}

fn truncate(mut message: String) -> String {
    if message.len() > MAX_MESSAGE_BYTES {
        message.truncate(message.floor_char_boundary(MAX_MESSAGE_BYTES));
        message.push_str("… [truncated]");
    }
    message
}
