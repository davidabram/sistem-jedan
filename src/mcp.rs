use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool, object,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;

use crate::decisions::{self, Client};
use crate::js;
use crate::logic;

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

    fn tool(&self) -> Tool {
        let description = format!(
            r#"Runs `code` as the body of an async function in a fresh QuickJS runtime and returns {{"result": value}}. Use top-level `await` and explicitly `return` a JSON-serializable value. Scripts have no filesystem, environment, module, timer or network access. There are two host APIs: `system1.decide({{state, questions}})` for probabilistic judgments and `logic.evaluate({{program, facts, query}})` for Datalog inference.

`system1.decide` calls the Decisions API and resolves to {{id, model, provider, answers, usage}} with answers keyed by question name.

- `state` is a string, object or array.
- `questions` maps names (1–{name} ASCII letters, digits, `_` or `-`) to questions. Each takes optional `instructions`. Unknown fields are rejected.
- `noul`: needs `instructions`, `criteria: {{true: "...", false: "..."}}` or both. Answer: `noul`, a probability from 0 to 1.
- `choice`: `criteria` maps at least 2 IDs to descriptions. Answer: `choice` (an ID) and optional `probabilities`.
- `score`: `criteria` lists at least 2 level descriptions in ascending order. Answer: `score` from 0 to criteria.length − 1, often fractional, with optional `probabilities` and `legend`.
- Answers may include `confidence`. Any answer can be `{{type: "refusal"}}`, so check `answer.type` first.

Run independent decisions concurrently with Promise.all, or Promise.allSettled to keep partial results. A failed decision rejects with an Error.

Example: `const d = await system1.decide({{state: "Checkout fails in Safari", questions: {{bug: {{type: "noul", instructions: "Is this a bug?"}}}}}}); const a = d.answers.bug; return a.type === "noul" ? a.noul : null;`

`logic.evaluate` synchronously runs an Ascent Datalog program in a fresh interpreter and returns the queried relations as {{name: [[...], ...]}}, tuples sorted ascending.

- `program`: Ascent source, e.g. `relation edge(i32, i32); relation path(i32, i32); path(x, y) <-- edge(x, y); path(x, z) <-- edge(x, y), path(y, z);`. Conditions use `if`, e.g. `if *p >= 80`; negation uses `!rel(x)`; nullary relations like `relation answered();` act as flags.
- `facts` (optional): maps relation names to arrays of tuples, e.g. {{edge: [[1, 2], [2, 3]]}}; a nullary fact is `[[]]`.
- `query`: relation names to return.
- Relations in `facts` or `query` may only use `String`, `bool`, `i32` and `f64` columns. Unknown relations, wrong arity and type mismatches (including non-integers or out-of-range numbers for `i32`) throw an Error whose message starts with `logic.evaluate:`.
- Turn answers into facts and keep refusals distinct from negative answers, e.g. `risk: a.type === "noul" ? [[Math.round(a.noul * 100)]] : []` plus `answered: a.type === "noul" ? [[]] : []`.

Limits: a {timeout} s deadline per execution covering both JavaScript and pending decisions, a {memory} MiB QuickJS heap, {calls} decide() calls per execution (every call counts), {input} MiB of JSON per decide() input, {result} MiB of JSON in the result and {source} MiB of source. At most {executions} executions and {requests} inference requests run at once; extra executions fail immediately. Promises still pending at the deadline fail the execution with a timeout. `logic.evaluate` accepts {logic_input} MiB of JSON input and stops after {iterations} fixpoint iterations per stratum, but runs natively outside the QuickJS heap limit and cannot be interrupted, so the deadline and cancellation take effect only after it returns. Keep programs small and bounded."#,
            name = decisions::MAX_QUESTION_NAME_BYTES,
            timeout = self.timeout.as_secs(),
            memory = js::MEMORY_LIMIT >> 20,
            calls = decisions::MAX_CALLS,
            input = decisions::MAX_INPUT_BYTES >> 20,
            result = js::MAX_RESULT_BYTES >> 20,
            source = MAX_SOURCE_BYTES >> 20,
            executions = MAX_CONCURRENT_EXECUTIONS,
            requests = decisions::MAX_CONCURRENT_REQUESTS,
            logic_input = logic::MAX_INPUT_BYTES >> 20,
            iterations = logic::MAX_ITERATIONS,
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
        let timeout = self.timeout;
        let client = Arc::clone(&self.client);
        let runtime = tokio::runtime::Handle::current();
        let execution = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            runtime.block_on(js::run(&code, timeout, client, context.ct))
        });
        Ok(match execution.await {
            Ok(Ok(result)) => CallToolResult::structured(json!({ "result": result })).into(),
            Ok(Err(error)) => failure(error.to_string()),
            Err(error) => failure(format!("execution thread failed: {error}")),
        })
    }
}

fn failure(message: String) -> CallToolResponse {
    CallToolResult::error(vec![ContentBlock::text(message)]).into()
}
