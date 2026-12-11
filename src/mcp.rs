use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool, object,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::decisions::{self, Client};
use crate::execution;

const EXECUTE: &str = "execute";
const MAX_SOURCE_BYTES: usize = 1024 * 1024;
const MAX_CONCURRENT_EXECUTIONS: usize = 4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    code: String,
}

#[derive(Clone)]
pub(super) struct Server {
    client: Arc<Client>,
    timeout: Duration,
    executions: Arc<Semaphore>,
}

impl Server {
    pub(super) fn new(client: Client, timeout: Duration) -> Self {
        Self {
            client: Arc::new(client),
            timeout,
            executions: Arc::new(Semaphore::new(MAX_CONCURRENT_EXECUTIONS)),
        }
    }

    /// Waits for every execution to finish its cleanup and release its slot.
    pub(super) async fn drain(&self) {
        let permits = u32::try_from(MAX_CONCURRENT_EXECUTIONS).unwrap_or(u32::MAX);
        let _ = self.executions.acquire_many(permits).await;
    }

    /// Runs `code` in a supervisor task that owns the execution slot, the worker and its
    /// inference tasks, and releases the slot only after cleanup.
    ///
    /// Cancelling `cancellation` or dropping the returned future cancels the execution; the
    /// supervisor still kills and reaps the worker before it ends.
    async fn supervise(
        &self,
        code: String,
        permit: OwnedSemaphorePermit,
        cancellation: &CancellationToken,
    ) -> Result<Value, execution::Error> {
        let token = cancellation.child_token();
        let _cancel_on_drop = token.clone().drop_guard();
        let timeout = self.timeout;
        let client = Arc::clone(&self.client);
        let supervisor = tokio::spawn(async move {
            let result = execution::run(&code, timeout, &client, &token).await;
            drop(permit);
            result
        });
        supervisor.await.map_err(execution::Error::Supervisor)?
    }

    fn tool(&self) -> Tool {
        let description = format!(
            r#"Runs `code`, JavaScript or TypeScript, in a fresh, OS-sandboxed Ibex worker process and returns {{"result": value}}. Top-level `await` works. `return` a JSON-serializable value or end with an expression. Scripts have no filesystem, environment, module, timer, network, `eval` or `Function` access, and built-in objects are frozen. The only host API is `tools.system1.decide({{state, questions}})`, which calls the Decisions API and resolves to {{id, model, provider, answers, usage}} with answers keyed by question name.

- `state` is a string, object or array.
- `questions` maps names (1–{name} ASCII letters, digits, `_` or `-`) to questions. Each takes optional `instructions`. Unknown fields are rejected.
- `noul`: needs `instructions`, `criteria: {{true: "...", false: "..."}}` or both. Answer: `noul`, a probability from 0 to 1.
- `choice`: `criteria` maps at least 2 IDs to descriptions. Answer: `choice` (an ID) and optional `probabilities`.
- `score`: `criteria` lists at least 2 level descriptions in ascending order. Answer: `score` from 0 to criteria.length − 1, often fractional, with optional `probabilities` and `legend`.
- Answers may include `confidence`. Any answer can be `{{type: "refusal"}}`, so check `answer.type` first.

Run independent decisions concurrently with Promise.all, or Promise.allSettled to keep partial results. A failed decision rejects with an Error. A call without `state` or `questions`, with non-JSON input or over the call limit throws a TypeError immediately.

Example: `const d = await tools.system1.decide({{state: "Checkout fails in Safari", questions: {{bug: {{type: "noul", instructions: "Is this a bug?"}}}}}}); const a = d.answers.bug; return a.type === "noul" ? a.noul : null;`

Limits: a {timeout} s deadline per execution covering both JavaScript and pending decisions, {fuel} million fuel units of interpreted instructions, a {memory} MiB heap, {calls} decide() calls per execution, {input} MiB of JSON per decide() input, {result} MiB of JSON in the result and {source} MiB of source. Running out of time, fuel or memory stops the execution and can't be caught. At most {executions} executions and {requests} inference requests run at once; extra executions fail immediately. An execution fails if it ends with a promise that can never settle."#,
            name = decisions::MAX_QUESTION_NAME_BYTES,
            timeout = self.timeout.as_secs(),
            fuel = execution::FUEL_BUDGET / 1_000_000,
            memory = execution::MEMORY_LIMIT >> 20,
            calls = decisions::MAX_CALLS,
            input = decisions::MAX_INPUT_BYTES >> 20,
            result = execution::MAX_RESULT_BYTES >> 20,
            source = MAX_SOURCE_BYTES >> 20,
            executions = MAX_CONCURRENT_EXECUTIONS,
            requests = decisions::MAX_CONCURRENT_REQUESTS,
        );
        let input = object(json!({
            "type": "object",
            "properties": {"code": {"type": "string"}},
            "required": ["code"],
            "additionalProperties": false,
        }));
        let output = object(json!({
            "type": "object",
            "properties": {"result": {}},
            "required": ["result"],
        }));
        Tool::new(EXECUTE, description, input).with_raw_output_schema(Arc::new(output))
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        )
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        (name == EXECUTE).then(|| self.tool())
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        std::future::ready(Ok(ListToolsResult::with_all_items(vec![self.tool()])))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if request.name != EXECUTE {
            return Err(ErrorData::invalid_params(
                format!("unknown tool: {}", request.name),
                None,
            ));
        }
        let arguments = serde_json::Value::Object(request.arguments.unwrap_or_default());
        let Arguments { code } = serde_json::from_value(arguments)
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        if code.len() > MAX_SOURCE_BYTES {
            return Err(ErrorData::invalid_params(
                format!("code exceeds {MAX_SOURCE_BYTES} bytes"),
                None,
            ));
        }
        let Ok(permit) = Arc::clone(&self.executions).try_acquire_owned() else {
            return Ok(failure(format!(
                "all {MAX_CONCURRENT_EXECUTIONS} execution slots are busy"
            )));
        };
        let result = self.supervise(code, permit, &context.ct).await;
        Ok(match result {
            Ok(result) => CallToolResult::structured(json!({ "result": result })).into(),
            Err(error) => failure(error.to_string()),
        })
    }
}

fn failure(message: String) -> CallToolResponse {
    CallToolResult::error(vec![ContentBlock::text(message)]).into()
}
