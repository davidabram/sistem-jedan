use rmcp::ErrorData;
use rmcp::RoleServer;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use schemars::JsonSchema;
use serde::Serialize;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use serde_json::json;

use crate::config::{BYTES_PER_MIB, ExecutionSettings};
use crate::decisions::{
    Client, MAX_NESTING_DEPTH, MAX_QUESTION_NAME_LEN, MIN_CHOICES, MIN_SCORE_LEVELS,
};
use crate::diagnostic;
use crate::roc::{
    ENGINE_KIND, Interpreter, MAX_BATCH_REQUESTS, MAX_OUTPUT_BYTES, MAX_RESPONSE_BYTES,
    MAX_SOURCE_BYTES, OUT_OF_MEMORY_KIND, RocError, TIMEOUT_KIND,
};
use crate::system1::{
    self, CALL_LIMIT_KIND, INPUT_BUDGET_KIND, INVALID_INPUT_KIND, PROVIDER_NOT_CONFIGURED_KIND,
    System1,
};

const EXECUTE: &str = "execute";
const MAX_SOURCE_KIB: usize = MAX_SOURCE_BYTES / 1024;
const MAX_DECISION_INPUT_MIB: usize = system1::MAX_DECISION_INPUT_BYTES / BYTES_PER_MIB;
const MAX_OUTPUT_MIB: usize = MAX_OUTPUT_BYTES / BYTES_PER_MIB;
const MAX_RESPONSE_MIB: usize = MAX_RESPONSE_BYTES / BYTES_PER_MIB;
const DECIDE_EXAMPLE: &str = r#"Answer : { answers : { bug : { type : Str } } }
Bug : { answers : { bug : { noul : Dec } } }

main! = || {
    json = System1.decide!(Json.to_str({
        state: "Checkout fails in Safari",
        questions: { bug: { type: "noul", instructions: "Is this a bug?" } },
    }))?
    answer : Answer
    answer = Json.parse(json)?
    if answer.answers.bug.type == "refusal" {
        Output.write!(Json.to_str({ refused: Bool.True }))?
    } else {
        bug : Bug
        bug = Json.parse(json)?
        Output.write!(Json.to_str({ refused: Bool.False, bug: bug.answers.bug.noul }))?
    }
    Ok({})
}"#;
const BATCH_EXAMPLE: &str = r#"Answer : { answers : { relevant : { type : Str } } }
Relevant : { answers : { relevant : { noul : Dec } } }

relevance : Str -> Try(Dec, [Refused, InvalidJson(Str)])
relevance = |json| {
    answer : Answer
    answer = Json.parse(json)?
    if answer.answers.relevant.type == "refusal" {
        Err(Refused)
    } else {
        relevant : Relevant
        relevant = Json.parse(json)?
        Ok(relevant.answers.relevant.noul)
    }
}

main! = || {
    items = ["Fix login redirect", "Update logo", "Rotate API keys"]
    requests = items.map(|item| Json.to_str({
        state: item,
        questions: { relevant: { type: "noul", instructions: "Is this security relevant?" } },
    }))
    results = System1.decide_all!(requests)
    var $relevant = []
    var $failed = []
    for pair in List.map2(items, results, |item, result| { item, result }) {
        match pair.result {
            Ok(json) => match relevance(json) {
                Ok(p) => if p > 0.5 { $relevant = $relevant.append(pair.item) } else { {} }
                Err(_) => { $failed = $failed.append({ item: pair.item, kind: "refused_or_undecodable" }) }
            }
            Err(DecisionFailed({ kind, message: _ })) => { $failed = $failed.append({ item: pair.item, kind }) }
        }
    }
    Output.write!(Json.to_str({ relevant: $relevant, failed: $failed }))?
    Ok({})
}"#;

#[derive(JsonSchema)]
#[schemars(deny_unknown_fields)]
struct ExecuteArgs {
    #[schemars(rename = "code")]
    _code: String,
}

#[derive(Serialize, JsonSchema)]
struct ExecuteOutput {
    result: serde_json::Value,
}

#[derive(Debug, thiserror::Error)]
enum ExecuteError {
    #[error("invalid arguments: expected only a string `code` field")]
    InvalidArguments,
    #[error("all execution slots are busy")]
    AtCapacity,
    #[error("execution thread failed: {0}")]
    Thread(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Roc(#[from] RocError),
}

impl ExecuteError {
    const fn kind(&self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::AtCapacity => "execution_capacity",
            Self::Thread(_) => ENGINE_KIND,
            Self::Roc(error) => error.kind(),
        }
    }
}

#[derive(Clone)]
pub(super) struct Server {
    settings: ExecutionSettings,
    interpreter: Interpreter,
    system1: Arc<System1>,
    executions: Arc<Semaphore>,
}

impl Server {
    pub(super) fn new(
        settings: ExecutionSettings,
        client: Option<Client>,
        interpreter: Interpreter,
    ) -> Self {
        let system1 = System1::new(
            client,
            settings.max_concurrent_requests,
            settings.max_calls_per_execution,
            settings.max_decision_input_total,
        );
        Self {
            executions: Arc::new(Semaphore::new(settings.max_concurrent_executions)),
            system1: Arc::new(system1),
            interpreter,
            settings,
        }
    }

    fn execute_tool(&self) -> Tool {
        let settings = &self.settings;
        Tool::new(
            EXECUTE,
            format!(
                r#"Runs `code`, a headerless Roc 0.1.0 program of at most {MAX_SOURCE_KIB} KiB of UTF-8, in a fresh sandboxed interpreter. Define `main! = || {{ ... }}` ending in `Ok({{}})` and call `Output.write!` exactly once with a JSON string. The response is {{"result": <that JSON>}}. Programs have no filesystem, environment, clock or network access except System1.

Roc 0.1.0 syntax: bindings `x = 1`; type annotations on their own line (`x : Dec`); lambdas `|a, b| a + b`; effectful calls end in `!`; method calls `items.map(f)`, `items.keep_if(f)`, `items.len()`, `n.to_str()`; `List.map2(a, b, f)`; interpolation "${{name}}"; `if c {{ a }} else {{ b }}`; `match r {{ Ok(x) => ..., Err(e) => ... }}`; `for x in items {{ ... }}` with mutable `var $acc = []` and `$acc = $acc.append(x)`; `?` returns early on `Err`. Write one-field records as `{{ name: name }}`, because `{{ name }}` is a block. Wrap statements inside a match branch in braces. Use `Dec` for decoded numbers and `Bool.True`/`Bool.False` for booleans.

Platform:
- `System1.decide! : Str => Try(Str, [DecisionFailed({{ kind : Str, message : Str }})])` sends one decision request JSON and returns the response JSON.
- `System1.decide_all! : List(Str) => List(Try(Str, [DecisionFailed({{ kind : Str, message : Str }})]))` runs up to {MAX_BATCH_REQUESTS} requests concurrently and returns their results in input order. One failed decision does not affect the others.
- `Output.write! : Str => Try({{}}, [OutputNotJson, OutputTooLarge])` sets the final result.
- `Json.to_str(value)` encodes records, lists, strings, numbers and booleans. `Json.parse(json)` decodes into the annotated record type, ignores unknown fields and fails with `InvalidJson(Str)` when a declared field is missing or has another type.

A decision request is `{{state, questions}}`. Unknown fields are rejected.
- State is a string, object or array, nested at most {MAX_NESTING_DEPTH} levels.
- Supply one or more named questions. Names use 1–{MAX_QUESTION_NAME_LEN} ASCII letters, digits, underscores or hyphens. Instructions and criteria descriptions must be nonblank.
- `noul`: needs `instructions`, criteria `{{true: "...", false: "..."}}` or both. Answer has `noul` (probability 0–1).
- `choice`: criteria map at least {MIN_CHOICES} IDs to descriptions. Answer has `choice` (an ID) and optional `probabilities`.
- `score`: criteria list at least {MIN_SCORE_LEVELS} descriptions in ascending order. Answer has `score`, the probability-weighted level from 0 to the number of levels − 1, often fractional, and optional `probabilities` and `legend`.
- Each question takes optional `instructions`.

The response is `{{id, model, provider, answers, usage}}` with answers keyed by question name. `id`, `provider`, `confidence` and usage costs may be null, so don't declare them in decoded types. Any answer can be a model refusal, `{{"type": "refusal"}}`, with no other fields: decode `type` first and decode the type-specific field only when it is not "refusal".

```roc
{DECIDE_EXAMPLE}
```

Run independent decisions in one `decide_all!` call, because clients may run tool calls one at a time:

```roc
{BATCH_EXAMPLE}
```

A failed decision is `Err(DecisionFailed({{kind, message}}))`. Kinds include `{PROVIDER_NOT_CONFIGURED_KIND}`, `{CALL_LIMIT_KIND}`, `{INPUT_BUDGET_KIND}`, `{INVALID_INPUT_KIND}` and provider failures (`authentication`, `http`, `timeout`, `transport`, `invalid_response`). Request JSON within the per-decision limit is charged to the execution's input budget before validation and never refunded. A call is charged only once its input validates.

Limits per execution: {timeout} s for everything including compilation (about 0.5 s) and inference waits, {memory} MiB of interpreter memory, {fuel} units of fuel, {cpu}{calls} decisions, {MAX_DECISION_INPUT_MIB} MiB per decision request, {input_total} MiB of decision requests in total, {MAX_RESPONSE_MIB} MiB of decision responses per System1 call and {MAX_OUTPUT_MIB} MiB of final output. At most {executions} executions and {requests} inference requests run at once.

Failures return `{{"error": {{"kind", "message"}}}}` with `isError: true`. Kinds: `invalid_arguments`, `source_too_large`, `compile_error` (syntax and type errors with Roc diagnostics), `runtime_error` (`main!` returned `Err`, a crash or a runtime error), `{TIMEOUT_KIND}`, `cancelled`, `{OUT_OF_MEMORY_KIND}`, `fuel_exhausted`, `{capacity}` (excess executions fail immediately), `missing_output`, `invalid_output`, `result_too_large`, `response_too_large`, `batch_too_large` and `{ENGINE_KIND}`."#,
                timeout = settings.limits.timeout.as_secs(),
                memory = settings.limits.memory_bytes / BYTES_PER_MIB,
                fuel = settings.limits.fuel,
                cpu = settings
                    .limits
                    .vcpu_per_execution
                    .map_or_default(|share| format!("{share} vCPU (CPU-bound work is paused to stay under it), ")),
                calls = settings.max_calls_per_execution,
                input_total = settings.max_decision_input_total.get() / BYTES_PER_MIB,
                executions = settings.max_concurrent_executions,
                requests = settings.max_concurrent_requests,
                capacity = ExecuteError::AtCapacity.kind(),
            ),
            rmcp::model::JsonObject::new(),
        )
        .with_input_schema::<ExecuteArgs>()
        .with_output_schema::<ExecuteOutput>()
    }

    async fn execute(
        &self,
        arguments: Option<rmcp::model::JsonObject>,
        cancellation: CancellationToken,
    ) -> Result<CallToolResult, ExecuteError> {
        let code = arguments
            .as_ref()
            .filter(|fields| fields.len() == 1)
            .and_then(|fields| fields.get("code"))
            .and_then(serde_json::Value::as_str)
            .ok_or(ExecuteError::InvalidArguments)?;
        if code.len() > MAX_SOURCE_BYTES {
            return Err(RocError::SourceTooLarge(code.len()).into());
        }
        let permit = Arc::clone(&self.executions)
            .try_acquire_owned()
            .map_err(|_| ExecuteError::AtCapacity)?;
        tracing::info!(code_bytes = code.len(), "executing Roc");
        let code = code.to_owned();
        let interpreter = self.interpreter.clone();
        let limits = self.settings.limits;
        let system1 = Arc::clone(&self.system1);
        let runtime = tokio::runtime::Handle::current();
        let output = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            runtime.block_on(interpreter.run(&code, limits, system1, cancellation))
        })
        .await??;
        tracing::info!(
            fuel_consumed = output.fuel_consumed,
            memory_bytes = output.memory_bytes,
            "execution finished"
        );
        Ok(CallToolResult::structured(json!(ExecuteOutput {
            result: output.result
        })))
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        )
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        match name {
            EXECUTE => Some(self.execute_tool()),
            _ => None,
        }
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        std::future::ready(Ok(ListToolsResult::with_all_items(vec![
            self.execute_tool(),
        ])))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        match request.name.as_ref() {
            EXECUTE => {
                let result = tokio::select! {
                    biased;
                    () = context.ct.cancelled() => return Err(ErrorData::internal_error("execution cancelled", None)),
                    result = self.execute(request.arguments, context.ct.clone()) => {
                        if context.ct.is_cancelled() {
                            return Err(ErrorData::internal_error("execution cancelled", None));
                        }
                        result
                    },
                };
                match result {
                    Ok(result) => Ok(result.into()),
                    Err(error) => {
                        let kind = error.kind();
                        let message = diagnostic::message(error);
                        tracing::info!(kind, %message, "execute failed");
                        Ok(CallToolResult::structured_error(json!({
                            "error": { "kind": kind, "message": message }
                        }))
                        .into())
                    }
                }
            }
            name => Err(ErrorData::invalid_params(
                diagnostic::message(format_args!("unknown tool: {name}")),
                None,
            )),
        }
    }
}

#[cfg(test)]
mod tests;
