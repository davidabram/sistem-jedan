use std::time::{Duration, Instant};

use rmcp::ServiceExt;
use rmcp::model::{CallToolResponse, JsonObject};
use rmcp::service::{Peer, RoleClient, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use serde_json::{Value, json};

use super::*;
use crate::config::ExecutionSettings;
use crate::fixture::{Provider, interpreter};
use crate::roc::Limits;

type McpClient = RunningService<RoleClient, ()>;

const README: &str = include_str!("../../README.md");
const PRELUDE: &str = r#"ask : Str, Str, Dec, U64 -> Str
ask = |outcome, label, value, delay_ms| {
    Json.to_str({
        state: { outcome, label, value, delay_ms },
        questions: { q: { type: "noul", instructions: "Decide." } },
    })
}

Header : { id : Str, answers : { q : { type : Str } } }

header : Str -> Try(Header, [InvalidJson(Str)])
header = |json| Json.parse(json)

describe : Try(Str, [DecisionFailed({ kind : Str, message : Str })]) -> Str
describe = |result| {
    match result {
        Ok(json) => {
            match header(json) {
                Ok(decision) => "${decision.id}:${decision.answers.q.type}"
                Err(_) => "undecodable"
            }
        }
        Err(DecisionFailed({ kind, message: _ })) => "error:${kind}"
    }
}

"#;
const HELLO: &str = "main! = || {\n    Output.write!(Json.to_str({ message: \"Hello from Roc\" }))?\n    Ok({})\n}\n";
const SPIN: &str = r#"spin : U64 -> U64
spin = |n| spin(n + 1)

main! = || {
    start = match System1.decide!("{}") {
        Ok(_) => 1
        Err(_) => 0
    }
    Output.write!(spin(start).to_str())?
    Ok({})
}
"#;

fn settings() -> ExecutionSettings {
    ExecutionSettings {
        limits: Limits::new(Duration::from_secs(20), 256 * BYTES_PER_MIB, None),
        ..ExecutionSettings::DEFAULT
    }
}

fn server(settings: ExecutionSettings, provider: Option<&Provider>) -> Server {
    Server::new(
        settings,
        provider.map(Provider::client),
        interpreter().clone(),
    )
}

async fn connect(server: Server) -> McpClient {
    let (client, transport) = tokio::io::duplex(1 << 16);
    tokio::spawn(async move {
        if let Ok(running) = server.serve(transport).await {
            let _ = running.waiting().await;
        }
    });
    ().serve(client).await.unwrap()
}

fn batch(requests: &[&str]) -> String {
    format!(
        "{PRELUDE}main! = || {{\n    results = System1.decide_all!([{}])\n    Output.write!(Json.to_str(results.map(describe)))?\n    Ok({{}})\n}}\n",
        requests.join(", ")
    )
}

fn arguments(code: &str) -> JsonObject {
    let mut arguments = JsonObject::new();
    arguments.insert("code".to_owned(), code.into());
    arguments
}

async fn call_with(peer: &Peer<RoleClient>, arguments: JsonObject) -> CallToolResult {
    let params = CallToolRequestParams::new(EXECUTE).with_arguments(arguments);
    match peer.call_tool_once(params).await.unwrap() {
        CallToolResponse::Complete(result) => result,
        other => panic!("unexpected response: {other:?}"),
    }
}

async fn call(peer: &Peer<RoleClient>, code: &str) -> CallToolResult {
    call_with(peer, arguments(code)).await
}

async fn success(peer: &Peer<RoleClient>, code: &str) -> Value {
    let result = call(peer, code).await;
    assert_ne!(result.is_error, Some(true), "{result:?}");
    let structured = result.structured_content.unwrap();
    assert_eq!(structured.as_object().unwrap().len(), 1);
    structured["result"].clone()
}

fn error(result: &CallToolResult) -> (String, String) {
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let error = &result.structured_content.as_ref().unwrap()["error"];
    (
        error["kind"].as_str().unwrap().to_owned(),
        error["message"].as_str().unwrap().to_owned(),
    )
}

async fn failure(peer: &Peer<RoleClient>, code: &str) -> (String, String) {
    error(&call(peer, code).await)
}

fn examples(text: &str) -> Vec<&str> {
    text.split("```roc\n")
        .skip(1)
        .map(|block| &block[..block.find("```").unwrap()])
        .collect()
}

#[tokio::test]
async fn lists_execute_and_runs_roc() {
    let client = connect(server(settings(), None)).await;
    let tools = client.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    let tool = &tools[0];
    assert_eq!(tool.name, EXECUTE);
    assert_eq!(
        Value::Object(tool.input_schema.as_ref().clone())["properties"],
        json!({ "code": { "type": "string" } })
    );
    assert!(tool.description.as_ref().unwrap().contains("Roc 0.1.0"));
    let result = call(client.peer(), HELLO).await;
    assert_eq!(
        result.structured_content,
        Some(json!({ "result": { "message": "Hello from Roc" } }))
    );
}

#[tokio::test]
async fn returns_structured_decisions() {
    let provider = Provider::start().await;
    let client = connect(server(settings(), Some(&provider))).await;
    let single = format!(
        "{PRELUDE}Noul : {{ answers : {{ q : {{ noul : Dec }} }} }}\n\nmain! = || {{\n    json = System1.decide!(ask(\"noul\", \"single\", 0.75, 0))?\n    decision : Noul\n    decision = Json.parse(json)?\n    answer = decision.answers.q.noul\n    Output.write!(Json.to_str({{ likely: answer > 0.5, noul: answer }}))?\n    Ok({{}})\n}}\n"
    );
    assert_eq!(
        success(client.peer(), &single).await,
        json!({ "likely": true, "noul": 0.75 })
    );
    assert_eq!(provider.received(), 1);
}

#[tokio::test]
async fn runs_concurrent_batches_with_partial_failures() {
    let provider = Provider::start().await;
    let client = connect(server(settings(), Some(&provider))).await;
    let source = batch(&[
        r#"ask("noul", "first", 0.9, 300)"#,
        r#"ask("refusal", "refused", 0, 300)"#,
        r#""{\"state\":""#,
        r#"ask("fail", "failed", 0, 300)"#,
        r#"ask("noul", "last", 0.6, 300)"#,
    ]);
    assert_eq!(
        success(client.peer(), &source).await,
        json!([
            "first:noul",
            "refused:refusal",
            "error:invalid_input",
            "error:http",
            "last:noul"
        ])
    );
    assert!(
        provider.busy() < Duration::from_millis(1000),
        "{:?}",
        provider.busy()
    );
    assert_eq!(provider.received(), 4);
    assert_eq!(provider.peak(), 4);
}

#[tokio::test]
async fn reports_compile_and_argument_errors() {
    let client = connect(server(settings(), None)).await;
    let peer = client.peer();
    let (kind, message) = failure(
        peer,
        "main! = || {\n    Output.write!(1 + \"two\")?\n    Ok({})\n}\n",
    )
    .await;
    assert_eq!(kind, "compile_error");
    assert!(
        message.contains("type mismatch") && message.contains("main.roc:2:"),
        "{message}"
    );
    assert!(!message.contains('\u{1b}'));
    let (kind, message) = failure(peer, "main! = || {\n    Output.write!(\"unterminated\n").await;
    assert_eq!(kind, "compile_error");
    assert!(message.contains("unclosed string"), "{message}");
    let (kind, _) = failure(peer, &format!("{HELLO}#{}", "x".repeat(MAX_SOURCE_BYTES))).await;
    assert_eq!(kind, "source_too_large");
    let mut extra = arguments(HELLO);
    extra.insert("timeout".to_owned(), 1.into());
    let mut wrong = JsonObject::new();
    wrong.insert("code".to_owned(), 1.into());
    for arguments in [extra, wrong, JsonObject::new()] {
        let (kind, _) = error(&call_with(peer, arguments).await);
        assert_eq!(kind, "invalid_arguments");
    }
    let (kind, message) = failure(peer, "main! = || {\n    Err(Nope)\n}\n").await;
    assert_eq!(
        (kind.as_str(), message.as_str()),
        ("runtime_error", "Roc program failed: Nope")
    );
}

#[tokio::test]
async fn reports_output_errors() {
    let client = connect(server(settings(), None)).await;
    let peer = client.peer();
    let (kind, _) = failure(peer, "main! = || {\n    Ok({})\n}\n").await;
    assert_eq!(kind, "missing_output");
    let (kind, _) = failure(
        peer,
        "main! = || {\n    Output.write!(\"{nope\")?\n    Ok({})\n}\n",
    )
    .await;
    assert_eq!(kind, "invalid_output");
    let (kind, _) = failure(
        peer,
        "main! = || {\n    Output.write!(\"1\")?\n    Output.write!(\"2\")?\n    Ok({})\n}\n",
    )
    .await;
    assert_eq!(kind, "invalid_output");
    let oversized = r#"main! = || {
    size = match System1.decide!("{}") {
        Ok(_) => 0
        Err(_) => 1048575
    }
    Output.write!("\"${Str.repeat("x", size)}\"")?
    Ok({})
}
"#;
    let (kind, message) = failure(peer, oversized).await;
    assert_eq!(kind, "result_too_large", "{message}");
}

#[tokio::test]
async fn runs_without_provider() {
    let client = connect(server(settings(), None)).await;
    let source = batch(&[r#"ask("noul", "a", 0.5, 0)"#]);
    assert_eq!(
        success(client.peer(), &source).await,
        json!(["error:provider_not_configured"])
    );
}

const HANG: &str = r#"main! = || {
    _ = System1.decide!(ask("hang", "hung", 0, 0))
    Output.write!("{}")?
    Ok({})
}
"#;

#[tokio::test]
async fn enforces_deadline_through_mcp() {
    let provider = Provider::start().await;
    let settings = ExecutionSettings {
        limits: Limits::new(Duration::from_secs(2), 256 * BYTES_PER_MIB, None),
        ..settings()
    };
    let client = connect(server(settings, Some(&provider))).await;
    let started = Instant::now();
    let (kind, message) = failure(client.peer(), &format!("{PRELUDE}{HANG}")).await;
    assert_eq!(
        (kind.as_str(), message.as_str()),
        (TIMEOUT_KIND, "execution exceeded the 2000ms deadline")
    );
    assert!(started.elapsed() < Duration::from_secs(4));
    provider
        .wait_for(|fixture| fixture.dropped.load(std::sync::atomic::Ordering::SeqCst) == 1)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn propagates_cancellation_and_releases_capacity() {
    let provider = Provider::start().await;
    let settings = ExecutionSettings {
        max_concurrent_executions: 1,
        ..settings()
    };
    let client = connect(server(settings, Some(&provider))).await;
    let peer = client.peer().clone();
    let hang = format!("{PRELUDE}{HANG}");
    let running = tokio::spawn(async move { call(&peer, &hang).await });
    provider
        .wait_for(|fixture| fixture.received.load(std::sync::atomic::Ordering::SeqCst) == 1)
        .await;
    let (kind, _) = failure(client.peer(), HELLO).await;
    assert_eq!(kind, "execution_capacity");
    running.abort();
    provider
        .wait_for(|fixture| fixture.dropped.load(std::sync::atomic::Ordering::SeqCst) == 1)
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        success(client.peer(), HELLO).await["message"],
        "Hello from Roc"
    );
    assert_eq!(provider.finished(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancels_while_waiting_for_inference_permit() {
    let provider = Provider::start().await;
    let settings = ExecutionSettings {
        max_concurrent_requests: 1,
        ..settings()
    };
    let client = connect(server(settings, Some(&provider))).await;
    let peer = client.peer().clone();
    let hang = format!("{PRELUDE}{HANG}");
    let holder = tokio::spawn(async move { call(&peer, &hang).await });
    provider
        .wait_for(|fixture| fixture.received.load(std::sync::atomic::Ordering::SeqCst) == 1)
        .await;
    let waiting = batch(&[r#"ask("noul", "waiting", 0.5, 0)"#]);
    let waiter = tokio::time::timeout(Duration::from_secs(2), call(client.peer(), &waiting)).await;
    assert!(waiter.is_err());
    holder.abort();
    provider
        .wait_for(|fixture| fixture.dropped.load(std::sync::atomic::Ordering::SeqCst) == 1)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(provider.received(), 1);
    let quick = batch(&[r#"ask("noul", "quick", 0.5, 0)"#]);
    assert_eq!(success(client.peer(), &quick).await, json!(["quick:noul"]));
    assert_eq!(provider.finished(), ["quick"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shares_inference_concurrency_and_isolates_budgets() {
    let provider = Provider::start().await;
    let settings = ExecutionSettings {
        max_concurrent_requests: 2,
        max_calls_per_execution: std::num::NonZeroU32::new(2).unwrap(),
        ..settings()
    };
    let client = connect(server(settings, Some(&provider))).await;
    let source = batch(&[
        r#"ask("noul", "a", 0.1, 150)"#,
        r#"ask("noul", "b", 0.2, 150)"#,
        r#"ask("noul", "c", 0.3, 150)"#,
    ]);
    let (first, second) = tokio::join!(
        success(client.peer(), &source),
        success(client.peer(), &source)
    );
    let expected = json!(["a:noul", "b:noul", "error:call_limit_exceeded"]);
    assert_eq!(first, expected);
    assert_eq!(second, expected);
    assert_eq!(provider.received(), 4);
    assert_eq!(provider.peak(), 2);
}

#[tokio::test]
async fn enforces_response_limit_through_mcp() {
    let provider = Provider::start().await;
    let mut settings = settings();
    settings.limits.response_bytes = 512 * 1024;
    let client = connect(server(settings, Some(&provider))).await;
    let large = batch(&[
        r#"ask("large", "614400", 0, 0)"#,
        r#"ask("hang", "hung", 0, 0)"#,
    ]);
    let (kind, message) = failure(client.peer(), &large).await;
    assert_eq!(kind, "response_too_large", "{message}");
    let small = batch(&[r#"ask("large", "1024", 0, 0)"#]);
    assert_eq!(
        success(client.peer(), &small).await,
        json!([format!("{}:noul", "x".repeat(1024))])
    );
}

#[tokio::test]
async fn reports_memory_exhaustion_and_recovers() {
    let mut settings = settings();
    settings.limits.memory_bytes = interpreter().minimum_memory_bytes() + 16 * BYTES_PER_MIB;
    let client = connect(server(settings, None)).await;
    let allocate = r#"main! = || {
    size = match System1.decide!("{}") {
        Ok(_) => 0
        Err(_) => 67108864
    }
    Output.write!(Str.count_utf8_bytes(Str.repeat("x", size)).to_str())?
    Ok({})
}
"#;
    let (kind, message) = failure(client.peer(), allocate).await;
    assert_eq!(kind, OUT_OF_MEMORY_KIND, "{message}");
    assert!(message.contains("MiB memory limit"), "{message}");
    assert_eq!(
        success(client.peer(), HELLO).await["message"],
        "Hello from Roc"
    );
}

#[tokio::test]
async fn reports_fuel_exhaustion_during_evaluation() {
    let mut settings = settings();
    settings.limits.fuel = 40_000_000_000;
    let client = connect(server(settings, None)).await;
    let (kind, message) = failure(client.peer(), SPIN).await;
    assert_eq!(kind, "fuel_exhausted", "{message}");
    assert_eq!(
        success(client.peer(), HELLO).await["message"],
        "Hello from Roc"
    );
}

#[tokio::test]
async fn runs_with_cpu_share() {
    let settings = ExecutionSettings {
        limits: Limits::new(Duration::from_secs(20), 256 * BYTES_PER_MIB, Some(0.5)),
        ..settings()
    };
    let client = connect(server(settings, None)).await;
    let tools = client.list_all_tools().await.unwrap();
    assert!(tools[0].description.as_ref().unwrap().contains("0.5 vCPU"));
    assert_eq!(
        success(client.peer(), HELLO).await["message"],
        "Hello from Roc"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serves_streamable_http_sessions() {
    let provider = Provider::start().await;
    let settings = ExecutionSettings {
        max_concurrent_executions: 1,
        ..settings()
    };
    let (router, shutdown) = crate::http_router(server(settings, Some(&provider)), Vec::new());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}{}",
        listener.local_addr().unwrap(),
        crate::HTTP_PATH
    );
    let http = tokio::spawn(async move { axum::serve(listener, router).await });
    let first = ().serve(StreamableHttpClientTransport::from_uri(url.as_str())).await.unwrap();
    let second = ().serve(StreamableHttpClientTransport::from_uri(url.as_str())).await.unwrap();
    assert_eq!(
        success(first.peer(), HELLO).await["message"],
        "Hello from Roc"
    );
    let peer = first.peer().clone();
    let hang = format!("{PRELUDE}{HANG}");
    let running = tokio::spawn(async move { call(&peer, &hang).await });
    provider
        .wait_for(|fixture| fixture.received.load(std::sync::atomic::Ordering::SeqCst) == 1)
        .await;
    let (kind, _) = failure(second.peer(), HELLO).await;
    assert_eq!(kind, "execution_capacity");
    running.abort();
    provider
        .wait_for(|fixture| fixture.dropped.load(std::sync::atomic::Ordering::SeqCst) == 1)
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        success(second.peer(), HELLO).await["message"],
        "Hello from Roc"
    );
    shutdown.cancel();
    http.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn documented_examples_run() {
    let provider = Provider::start().await;
    let client = connect(server(settings(), Some(&provider))).await;
    let description = client.list_all_tools().await.unwrap()[0]
        .description
        .clone()
        .unwrap();
    let description_examples = examples(&description);
    let readme_examples = examples(README);
    assert_eq!(description_examples.len(), 2);
    assert!(readme_examples.len() >= 8);
    for example in description_examples.into_iter().chain(readme_examples) {
        let result = success(client.peer(), example).await;
        assert!(
            result.is_object() || result.is_array(),
            "{example}\n{result}"
        );
    }
}
