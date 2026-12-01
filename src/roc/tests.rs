use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::json;

use super::*;
use crate::cpu;
use crate::fixture::{Provider, interpreter, system1};
use crate::system1::MAX_DECISION_INPUT_BYTES;

const LIMITS: Limits = Limits::new(Duration::from_secs(30), 256 * BYTES_PER_MIB, None);
const HELLO: &str = "main! = || {\n    Output.write!(Json.to_str({ message: \"Hello from Roc\" }))?\n    Ok({})\n}\n";
const COMPUTE: &str = r#"fib = |n| if n < 2 n else fib(n - 1) + fib(n - 2)

main! = || {
    numbers : List(I64)
    numbers = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
    squares = numbers.keep_if(|n| n % 2 == 0).map(|n| n * n)
    total = squares.fold(0, |acc, n| acc + n)
    count : I64
    count = 20
    Output.write!(Json.to_str("sum=${total.to_str()} fib=${fib(count).to_str()}"))?
    Ok({})
}
"#;
const ILL_TYPED: &str = "main! = || {\n    Output.write!(1 + \"two\")?\n    Ok({})\n}\n";
const MALFORMED: &str = "main! = || {\n    Output.write!(\"unterminated\n    Ok({\n";

fn offline() -> Arc<System1> {
    system1(None, 1, 1, 1)
}

async fn run(source: &str, limits: Limits) -> Result<Output, RocError> {
    interpreter()
        .run(source, limits, offline(), CancellationToken::new())
        .await
}

async fn execute(source: &str, system1: &Arc<System1>) -> Result<serde_json::Value, RocError> {
    interpreter()
        .run(
            source,
            LIMITS,
            Arc::clone(system1),
            CancellationToken::new(),
        )
        .await
        .map(|output| output.result)
}

fn compile_error(result: Result<Output, RocError>) -> String {
    match result {
        Err(RocError::Compile(diagnostics)) => diagnostics,
        other => panic!("expected a compilation failure, got {other:?}"),
    }
}

#[tokio::test]
async fn writes_hello() {
    let output = run(HELLO, LIMITS).await.unwrap();
    assert_eq!(output.result, json!({ "message": "Hello from Roc" }));
}

#[tokio::test]
async fn computes_in_roc() {
    let output = run(COMPUTE, LIMITS).await.unwrap();
    assert_eq!(output.result, "sum=220 fib=6765");
    let changed = run(&COMPUTE.replace("count = 20", "count = 21"), LIMITS)
        .await
        .unwrap();
    assert_eq!(changed.result, "sum=220 fib=10946");
}

#[tokio::test]
async fn rejects_ill_typed_program() {
    let diagnostics = compile_error(run(ILL_TYPED, LIMITS).await);
    assert!(diagnostics.contains("type mismatch"), "{diagnostics}");
    assert!(diagnostics.contains("main.roc:2:"), "{diagnostics}");
    assert!(!diagnostics.contains('\u{1b}'), "{diagnostics:?}");
}

#[tokio::test]
async fn reports_syntax_errors() {
    let diagnostics = compile_error(run(MALFORMED, LIMITS).await);
    assert!(diagnostics.contains("unclosed string"), "{diagnostics}");
    assert!(!diagnostics.contains('\u{1b}'), "{diagnostics:?}");
}

#[tokio::test]
async fn reports_runtime_failures() {
    let failed = "main! = || {\n    Err(Nope(\"bad\"))\n}\n";
    let result = run(failed, LIMITS).await;
    assert!(
        matches!(&result, Err(RocError::Runtime(message)) if message == "Roc program failed: Nope(\"bad\")"),
        "{result:?}"
    );
    let crashed = r#"main! = || {
    size = match System1.decide!("{}") {
        Ok(_) => 0
        Err(_) => 3
    }
    crash "boom ${Str.repeat("a", size)}"
}
"#;
    let result = run(crashed, LIMITS).await;
    assert!(
        matches!(&result, Err(RocError::Runtime(message)) if message.contains("boom aaa") && message.contains("unreachable")),
        "{result:?}"
    );
    let divided = r#"main! = || {
    zero = match System1.decide!("{}") {
        Ok(_) => 1
        Err(_) => 0
    }
    n : I64
    n = 10
    Output.write!((n // zero).to_str())?
    Ok({})
}
"#;
    let result = run(divided, LIMITS).await;
    assert!(
        matches!(&result, Err(RocError::Runtime(message)) if message.contains("I64 division by zero")),
        "{result:?}"
    );
}

#[tokio::test]
async fn bounds_diagnostics() {
    let source = r#"main! = || {
    size = match System1.decide!("{}") {
        Ok(_) => 0
        Err(_) => 200000
    }
    Err(Large(Str.repeat("e", size)))
}
"#;
    let error = run(source, LIMITS).await.unwrap_err();
    let RocError::Runtime(message) = &error else {
        panic!("{error:?}");
    };
    assert!(message.starts_with("Roc program failed: Large(\"eee"));
    assert_eq!(message.len(), MAX_DIAGNOSTIC_BYTES);
    assert!(diagnostic::message(&error).len() <= diagnostic::MAX_BYTES);
}

#[tokio::test]
async fn isolates_executions() {
    let first = run(&HELLO.replace("Hello from Roc", "first"), LIMITS)
        .await
        .unwrap();
    let diagnostics = compile_error(run(ILL_TYPED, LIMITS).await);
    let second = run(&HELLO.replace("Hello from Roc", "second"), LIMITS)
        .await
        .unwrap();
    assert_eq!(first.result, json!({ "message": "first" }));
    assert_eq!(second.result, json!({ "message": "second" }));
    assert!(!diagnostics.contains("first"));
    assert_eq!(first.memory_bytes, second.memory_bytes);
}

#[tokio::test]
async fn recovers_after_failure() {
    compile_error(run(MALFORMED, LIMITS).await);
    assert_eq!(
        run(HELLO, LIMITS).await.unwrap().result,
        json!({ "message": "Hello from Roc" })
    );
}

#[tokio::test]
async fn rejects_oversized_source() {
    let source = format!("{HELLO}#{}", "x".repeat(MAX_SOURCE_BYTES));
    assert!(matches!(
        run(&source, LIMITS).await,
        Err(RocError::SourceTooLarge(len)) if len == source.len()
    ));
}

#[tokio::test]
async fn stops_when_fuel_runs_out() {
    let limits = Limits {
        fuel: 1_000_000,
        ..LIMITS
    };
    let result = run(HELLO, limits).await;
    assert!(
        matches!(result, Err(RocError::FuelExhausted(1_000_000))),
        "{result:?}"
    );
}

#[tokio::test]
async fn validates_memory_limit_against_module() {
    let minimum = interpreter().minimum_memory_bytes();
    assert!(minimum > 200 * BYTES_PER_MIB && minimum <= 256 * BYTES_PER_MIB);
    interpreter().check(&LIMITS).unwrap();
    let limits = Limits {
        memory_bytes: 64 * BYTES_PER_MIB,
        ..LIMITS
    };
    let error = interpreter().check(&limits).unwrap_err();
    let required = minimum.div_ceil(BYTES_PER_MIB);
    assert!(
        error.to_string().contains(&format!(
            "set execution.memory_limit_mb to {required} or more"
        )),
        "{error}"
    );
    let result = run(HELLO, limits).await;
    assert!(
        matches!(result, Err(RocError::OutOfMemory { limit, .. }) if limit == 64 * BYTES_PER_MIB),
        "{result:?}"
    );
}

const ALLOCATE: &str = r#"main! = || {
    size = match System1.decide!("{}") {
        Ok(_) => 0
        Err(_) => SIZE
    }
    Output.write!(Str.count_utf8_bytes(Str.repeat("x", size)).to_str())?
    Ok({})
}
"#;

#[tokio::test]
async fn reports_guest_memory_exhaustion() {
    let limits = Limits {
        memory_bytes: interpreter().minimum_memory_bytes() + 16 * BYTES_PER_MIB,
        ..LIMITS
    };
    let small = run(&ALLOCATE.replace("SIZE", "1048576"), limits)
        .await
        .unwrap();
    assert_eq!(small.result, 1_048_576);
    let result = run(&ALLOCATE.replace("SIZE", "67108864"), limits).await;
    assert!(
        matches!(result, Err(RocError::OutOfMemory { limit, .. }) if limit == limits.memory_bytes),
        "{result:?}"
    );
    assert_eq!(
        run(HELLO, limits).await.unwrap().result["message"],
        "Hello from Roc"
    );
}

const SPIN_OFFLINE: &str = r#"spin : U64 -> U64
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

async fn on_execution_thread(
    source: &'static str,
    limits: Limits,
    system1: Arc<System1>,
    cancellation: CancellationToken,
) -> (Result<Output, RocError>, Duration, Duration) {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let cpu = cpu::thread_cpu_time();
        let result = runtime.block_on(interpreter().run(source, limits, system1, cancellation));
        (
            result,
            started.elapsed(),
            cpu::thread_cpu_time().saturating_sub(cpu),
        )
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn throttles_cpu_bound_execution() {
    let limits = Limits {
        timeout: Duration::from_secs(3),
        fuel: u64::MAX / 2,
        ..LIMITS
    };
    let (result, wall, cpu) =
        on_execution_thread(SPIN_OFFLINE, limits, offline(), CancellationToken::new()).await;
    assert!(matches!(result, Err(RocError::Timeout(_))), "{result:?}");
    assert!(
        cpu.as_secs_f64() > 0.5 * wall.as_secs_f64(),
        "{cpu:?} of {wall:?}"
    );
    let throttled = Limits {
        vcpu_per_execution: Some(0.25),
        ..limits
    };
    let ticker = tokio::spawn(async {
        let mut late = Duration::ZERO;
        for _ in 0..100 {
            let started = Instant::now();
            tokio::time::sleep(Duration::from_millis(20)).await;
            late = late.max(started.elapsed().saturating_sub(Duration::from_millis(20)));
        }
        late
    });
    let (result, wall, cpu) =
        on_execution_thread(SPIN_OFFLINE, throttled, offline(), CancellationToken::new()).await;
    assert!(matches!(result, Err(RocError::Timeout(_))), "{result:?}");
    assert!(
        wall < limits.timeout + Duration::from_millis(200),
        "{wall:?}"
    );
    let share = cpu.as_secs_f64() / wall.as_secs_f64();
    assert!((0.05..0.35).contains(&share), "{cpu:?} of {wall:?}");
    assert!(ticker.await.unwrap() < Duration::from_millis(250));
}

const WAIT: &str = r#"main! = || {
    json = System1.decide!(Json.to_str({
        state: { outcome: "noul", label: "slow", value: 0.5, delay_ms: 2000 },
        questions: { q: { type: "noul", instructions: "Decide." } },
    }))?
    Output.write!(Json.to_str(Str.count_utf8_bytes(json)))?
    Ok({})
}
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn throttling_ignores_inference_waits_and_honours_cancellation() {
    let provider = Provider::start().await;
    let limits = Limits {
        vcpu_per_execution: Some(0.5),
        ..LIMITS
    };
    let (result, wall, cpu) = on_execution_thread(
        WAIT,
        limits,
        provider.system1(1, 8, 1 << 20),
        CancellationToken::new(),
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    assert!(cpu < Duration::from_millis(1500), "{cpu:?}");
    let unthrottled_wall = Duration::from_millis(2000) + cpu;
    assert!(
        wall < unthrottled_wall + cpu + Duration::from_millis(500),
        "{wall:?} with {cpu:?} CPU"
    );
    let throttled = Limits {
        vcpu_per_execution: Some(0.1),
        fuel: u64::MAX / 2,
        ..LIMITS
    };
    let cancellation = CancellationToken::new();
    let run = tokio::spawn(on_execution_thread(
        SPIN_OFFLINE,
        throttled,
        offline(),
        cancellation.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let cancelled = Instant::now();
    cancellation.cancel();
    let (result, _, _) = run.await.unwrap();
    assert!(matches!(result, Err(RocError::Cancelled)), "{result:?}");
    assert!(cancelled.elapsed() < Duration::from_millis(500));
}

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

Noul : { answers : { q : { noul : Dec } } }

noul : Str -> Try(Noul, [InvalidJson(Str)])
noul = |json| Json.parse(json)

describe : Try(Str, [DecisionFailed({ kind : Str, message : Str })]) -> Str
describe = |result| {
    match result {
        Ok(json) => {
            match header(json) {
                Ok(decision) => {
                    if decision.answers.q.type == "refusal" {
                        "${decision.id}:refusal"
                    } else {
                        match noul(json) {
                            Ok(answer) => "${decision.id}:${answer.answers.q.noul.to_str()}"
                            Err(_) => "${decision.id}:undecodable"
                        }
                    }
                }
                Err(_) => "undecodable"
            }
        }
        Err(DecisionFailed({ kind, message: _ })) => "error:${kind}"
    }
}

"#;

const SINGLE: &str = r#"main! = || {
    json = System1.decide!(ask("noul", "single", 0.75, 0))?
    decision = noul(json)?
    answer = decision.answers.q.noul
    Output.write!(Json.to_str({ likely: answer > 0.5, noul: answer }))?
    Ok({})
}
"#;

const CHAINED: &str = r#"main! = || {
    first = noul(System1.decide!(ask("noul", "first", 0.25, 0))?)?
    label = "second-after-${first.answers.q.noul.to_str()}"
    second = header(System1.decide!(ask("noul", label, 0.5, 0))?)?
    Output.write!(Json.to_str({ first: first.answers.q.noul, second: second.id }))?
    Ok({})
}
"#;

const CONCURRENT: &str = r#"main! = || {
    results = System1.decide_all!([
        ask("noul", "a", 0.1, 400),
        ask("noul", "b", 0.2, 100),
        ask("noul", "c", 0.3, 300),
        ask("noul", "d", 0.4, 200),
    ])
    Output.write!(Json.to_str({ results: results.map(describe) }))?
    Ok({})
}
"#;

const SEQUENTIAL: &str = r#"main! = || {
    a = describe(System1.decide!(ask("noul", "a", 0.1, 400)))
    b = describe(System1.decide!(ask("noul", "b", 0.2, 100)))
    c = describe(System1.decide!(ask("noul", "c", 0.3, 300)))
    d = describe(System1.decide!(ask("noul", "d", 0.4, 200)))
    Output.write!(Json.to_str({ results: [a, b, c, d] }))?
    Ok({})
}
"#;

const PARTIAL: &str = r#"main! = || {
    results = System1.decide_all!([
        ask("noul", "first", 0.9, 0),
        ask("refusal", "refused", 0, 0),
        "{\"state\":",
        ask("fail", "failed", 0, 0),
        ask("noul", "last", 0.6, 0),
    ])
    successes = results.keep_if(|result| result.is_ok()).len()
    Output.write!(Json.to_str({ results: results.map(describe), successes }))?
    Ok({})
}
"#;

const ROUND_TRIP: &str = r#"main! = || {
    short = "héllo"
    long = Str.repeat("Roc→Rust 🦀 ", 40)
    short_echo = header(System1.decide!(ask("noul", short, 0.5, 0))?)?.id
    long_echo = header(System1.decide!(ask("noul", long, 0.5, 0))?)?.id
    failure = match System1.decide!(ask("fail", "boom", 0, 0)) {
        Ok(_) => { kind: "none", message: "" }
        Err(DecisionFailed(error)) => error
    }
    Output.write!(Json.to_str({
        short: Str.concat(short_echo, "!"),
        short_matches: short_echo == short,
        long_bytes: Str.count_utf8_bytes(Str.concat(long_echo, long_echo)),
        long_matches: long_echo == long,
        kind: failure.kind,
        message: failure.message,
    }))?
    Ok({})
}
"#;

fn program(body: &str) -> String {
    format!("{PRELUDE}{body}")
}

#[tokio::test]
async fn round_trips_dynamic_strings() {
    let provider = Provider::start().await;
    let result = execute(&program(ROUND_TRIP), &provider.system1(4, 8, 1 << 20))
        .await
        .unwrap();
    let long = "Roc→Rust 🦀 ".repeat(40);
    assert_eq!(result["short"], "héllo!");
    assert_eq!(result["short_matches"], true);
    assert_eq!(result["long_bytes"], 2 * long.len());
    assert_eq!(result["long_matches"], true);
    assert_eq!(result["kind"], "http");
    assert_eq!(
        result["message"],
        "Decisions API returned HTTP 500 Internal Server Error"
    );
}

#[tokio::test]
async fn decides_once() {
    let provider = Provider::start().await;
    let result = execute(&program(SINGLE), &provider.system1(1, 1, 1 << 20))
        .await
        .unwrap();
    assert_eq!(
        json!({ "result": result }),
        json!({ "result": { "likely": true, "noul": 0.75 } })
    );
    assert_eq!(provider.received(), 1);
}

#[tokio::test]
async fn chains_decisions() {
    let provider = Provider::start().await;
    let result = execute(&program(CHAINED), &provider.system1(1, 2, 1 << 20))
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({ "first": 0.25, "second": "second-after-0.25" })
    );
    assert_eq!(provider.finished(), ["first", "second-after-0.25"]);
}

#[tokio::test]
async fn decides_concurrently_in_input_order() {
    let provider = Provider::start().await;
    let result = execute(&program(CONCURRENT), &provider.system1(8, 4, 1 << 20))
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({ "results": ["a:0.1", "b:0.2", "c:0.3", "d:0.4"] })
    );
    assert_eq!(provider.finished(), ["b", "d", "c", "a"]);
    assert_eq!(provider.peak(), 4);
    assert!(
        provider.busy() < Duration::from_millis(1000),
        "{:?}",
        provider.busy()
    );
}

#[tokio::test]
async fn keeps_partial_batch_results() {
    let provider = Provider::start().await;
    let result = execute(&program(PARTIAL), &provider.system1(8, 8, 1 << 20))
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({
            "results": ["first:0.9", "refused:refusal", "error:invalid_input", "error:http", "last:0.6"],
            "successes": 3,
        })
    );
    assert_eq!(provider.received(), 4);
}

const KINDS: &str = r"main! = || {
    results = System1.decide_all!(requests)
    Output.write!(Json.to_str(results.map(describe)))?
    Ok({})
}
";

fn batch(requests: &[&str]) -> String {
    format!("{PRELUDE}requests = [{}]\n\n{KINDS}", requests.join(", "))
}

#[tokio::test]
async fn enforces_call_limit() {
    let provider = Provider::start().await;
    let source = batch(&[
        r#"ask("noul", "a", 0.1, 0)"#,
        r#"ask("noul", "b", 0.2, 0)"#,
        r#"ask("noul", "c", 0.3, 0)"#,
    ]);
    let result = execute(&source, &provider.system1(8, 2, 1 << 20))
        .await
        .unwrap();
    assert_eq!(
        result,
        json!(["a:0.1", "b:0.2", "error:call_limit_exceeded"])
    );
    assert_eq!(provider.received(), 2);
}

const OVERSIZED: &str = r#"main! = || {
    size = match System1.decide!("{}") {
        Ok(_) => 0
        Err(_) => SIZE
    }
    results = System1.decide_all!([Str.repeat(" ", size), ask("noul", "a", 0.1, 0), ask("noul", "b", 0.2, 0)])
    Output.write!(Json.to_str(results.map(describe)))?
    Ok({})
}
"#;

#[tokio::test]
async fn enforces_input_limits() {
    let provider = Provider::start().await;
    let source = program(&OVERSIZED.replace("SIZE", &(MAX_DECISION_INPUT_BYTES + 1).to_string()));
    let result = execute(&source, &provider.system1(8, 8, 200))
        .await
        .unwrap();
    assert_eq!(
        result,
        json!([
            "error:invalid_input",
            "a:0.1",
            "error:input_budget_exceeded"
        ])
    );
    assert_eq!(provider.received(), 1);
}

#[tokio::test]
async fn charges_invalid_requests_bytes_but_not_calls() {
    let provider = Provider::start().await;
    let source = batch(&[r#""{}""#, r#""[]""#, r#"ask("noul", "a", 0.1, 0)"#]);
    let result = execute(&source, &provider.system1(8, 1, 1 << 20))
        .await
        .unwrap();
    assert_eq!(
        result,
        json!(["error:invalid_input", "error:invalid_input", "a:0.1"])
    );
    let valid = r#"ask("noul", "a", 0.1, 0)"#;
    let source = batch(&[r#""{}""#, valid]);
    let exact = provider.system1(8, 8, 200);
    let result = execute(&source, &exact).await.unwrap();
    assert_eq!(result, json!(["error:invalid_input", "a:0.1"]));
    let tight = provider.system1(8, 8, 2 + request_len().await - 1);
    let result = execute(&source, &tight).await.unwrap();
    assert_eq!(
        result,
        json!(["error:invalid_input", "error:input_budget_exceeded"])
    );
}

async fn request_len() -> usize {
    let source = format!(
        "{PRELUDE}main! = || {{\n    Output.write!(Json.to_str(Str.count_utf8_bytes(ask(\"noul\", \"a\", 0.1, 0))))?\n    Ok({{}})\n}}\n"
    );
    let result = execute(&source, &offline()).await.unwrap();
    usize::try_from(result.as_u64().unwrap()).unwrap()
}

#[tokio::test]
async fn budgets_are_independent_per_execution() {
    let provider = Provider::start().await;
    let shared = provider.system1(8, 1, 1 << 20);
    let source = batch(&[r#"ask("noul", "a", 0.1, 0)"#, r#"ask("noul", "b", 0.2, 0)"#]);
    for _ in 0..2 {
        let result = execute(&source, &shared).await.unwrap();
        assert_eq!(result, json!(["a:0.1", "error:call_limit_exceeded"]));
    }
    assert_eq!(provider.received(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shares_global_concurrency_across_executions() {
    let provider = Provider::start().await;
    let shared = provider.system1(2, 8, 1 << 20);
    let source = batch(&[
        r#"ask("noul", "a", 0.1, 150)"#,
        r#"ask("noul", "b", 0.2, 150)"#,
        r#"ask("noul", "c", 0.3, 150)"#,
    ]);
    let (first, second) = tokio::join!(execute(&source, &shared), execute(&source, &shared));
    let expected = json!(["a:0.1", "b:0.2", "c:0.3"]);
    assert_eq!(first.unwrap(), expected);
    assert_eq!(second.unwrap(), expected);
    assert_eq!(provider.received(), 6);
    assert_eq!(provider.peak(), 2);
}

const HANG: &str = r#"main! = || {
    _ = System1.decide!(ask("hang", "hung", 0, 0))
    _ = System1.decide!(ask("noul", "after", 0.5, 0))
    Output.write!("{}")?
    Ok({})
}
"#;

async fn quick(shared: &Arc<System1>) {
    let source = batch(&[r#"ask("noul", "quick", 0.5, 0)"#]);
    let result = tokio::time::timeout(Duration::from_secs(20), execute(&source, shared))
        .await
        .unwrap();
    assert_eq!(result.unwrap(), json!(["quick:0.5"]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancels_in_flight_and_waiting_requests() {
    let interpreter = interpreter();
    let provider = Provider::start().await;
    let shared = provider.system1(1, 8, 1 << 20);
    let holder = CancellationToken::new();
    let waiter = CancellationToken::new();
    let hang = program(HANG);
    let waiting = batch(&[r#"ask("noul", "waiting", 0.5, 0)"#]);
    let first = {
        let shared = Arc::clone(&shared);
        let holder = holder.clone();
        let hang = hang.clone();
        tokio::spawn(async move { interpreter.run(&hang, LIMITS, shared, holder).await })
    };
    provider
        .wait_for(|fixture| fixture.received.load(Ordering::SeqCst) == 1)
        .await;
    let second = {
        let shared = Arc::clone(&shared);
        let waiter = waiter.clone();
        tokio::spawn(async move { interpreter.run(&waiting, LIMITS, shared, waiter).await })
    };
    tokio::time::sleep(Duration::from_secs(3)).await;
    waiter.cancel();
    assert!(matches!(second.await.unwrap(), Err(RocError::Cancelled)));
    assert_eq!(provider.received(), 1);
    holder.cancel();
    assert!(matches!(first.await.unwrap(), Err(RocError::Cancelled)));
    provider
        .wait_for(|fixture| fixture.dropped.load(Ordering::SeqCst) == 1)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(provider.received(), 1);
    assert_eq!(provider.finished(), Vec::<String>::new());
    quick(&shared).await;
}

#[tokio::test]
async fn deadline_expires_during_provider_request() {
    let provider = Provider::start().await;
    let shared = provider.system1(1, 8, 1 << 20);
    let limits = Limits {
        timeout: Duration::from_secs(8),
        ..LIMITS
    };
    let interpreter = interpreter();
    let started = Instant::now();
    let result = interpreter
        .run(
            &program(HANG),
            limits,
            Arc::clone(&shared),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(result, Err(RocError::Timeout(_))), "{result:?}");
    assert!(started.elapsed() < limits.timeout + Duration::from_secs(1));
    provider
        .wait_for(|fixture| fixture.dropped.load(Ordering::SeqCst) == 1)
        .await;
    assert_eq!(provider.received(), 1);
    quick(&shared).await;
}

const SPIN: &str = r#"spin : U64 -> U64
spin = |n| spin(n + 1)

main! = || {
    start = match System1.decide!(ask("noul", "before-loop", 0.5, 0)) {
        Ok(json) => Str.count_utf8_bytes(json)
        Err(_) => 0
    }
    Output.write!(spin(start).to_str())?
    Ok({})
}
"#;

#[tokio::test]
async fn interrupts_nonterminating_evaluation() {
    let provider = Provider::start().await;
    let shared = provider.system1(1, 8, 1 << 20);
    let limits = Limits {
        timeout: Duration::from_secs(8),
        fuel: u64::MAX / 2,
        ..LIMITS
    };
    let result = interpreter()
        .run(
            &program(SPIN),
            limits,
            Arc::clone(&shared),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(result, Err(RocError::Timeout(_))), "{result:?}");
    assert_eq!(provider.finished(), ["before-loop"]);
    let cancellation = CancellationToken::new();
    let run = {
        let cancellation = cancellation.clone();
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            interpreter()
                .run(&program(SPIN), LIMITS, shared, cancellation)
                .await
        })
    };
    provider
        .wait_for(|fixture| fixture.received.load(Ordering::SeqCst) == 2)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    cancellation.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(RocError::Cancelled)), "{result:?}");
    let frontend = interpreter()
        .run(
            &program(&REPEATED.replace("COUNT", "1")),
            LIMITS,
            offline(),
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .fuel_consumed;
    let limits = Limits {
        fuel: 3 * frontend,
        ..LIMITS
    };
    let result = interpreter()
        .run(&program(SPIN), limits, shared, CancellationToken::new())
        .await;
    assert!(
        matches!(result, Err(RocError::FuelExhausted(_))),
        "{result:?}"
    );
    assert_eq!(provider.received(), 3);
}

const REPEATED: &str = r#"repeat! : U64, U64 => U64
repeat! = |remaining, failures| {
    if remaining == 0 {
        failures
    } else {
        match System1.decide!(ask("noul", "x", 0.5, 0)) {
            Ok(_) => repeat!(remaining - 1, failures)
            Err(_) => repeat!(remaining - 1, failures + 1)
        }
    }
}

main! = || {
    Output.write!(repeat!(COUNT, 0).to_str())?
    Ok({})
}
"#;

#[tokio::test]
async fn repeats_hosted_calls_without_growing_memory() {
    let run = async |count: u64| {
        interpreter()
            .run(
                &program(&REPEATED.replace("COUNT", &count.to_string())),
                LIMITS,
                offline(),
                CancellationToken::new(),
            )
            .await
            .unwrap()
    };
    let few = run(10).await;
    let many = run(1000).await;
    assert_eq!(few.result, json!(10));
    assert_eq!(many.result, json!(1000));
    assert_eq!(few.memory_bytes, many.memory_bytes);
}

const LARGE: &str = r#"main! = || {
    json = System1.decide!(ask("large", "SIZE", 0, 0))?
    decision = header(json)?
    Output.write!(Json.to_str({ id_bytes: Str.count_utf8_bytes(decision.id), json_bytes: Str.count_utf8_bytes(json) }))?
    Ok({})
}
"#;

#[tokio::test]
async fn returns_large_strings_and_bounds_responses() {
    let provider = Provider::start().await;
    let shared = provider.system1(1, 8, 1 << 20);
    let size: u64 = 900 * 1024;
    let source = program(&LARGE.replace("SIZE", &size.to_string()));
    let result = execute(&source, &shared).await.unwrap();
    assert_eq!(result["id_bytes"], size);
    assert!(result["json_bytes"].as_u64().unwrap() > size);
    let limits = Limits {
        response_bytes: 512 * 1024,
        ..LIMITS
    };
    let result = interpreter()
        .run(
            &source,
            limits,
            Arc::clone(&shared),
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(result, Err(RocError::ResponseTooLarge(limit)) if limit == 512 * 1024),
        "{result:?}"
    );
    let result = execute(&source, &shared).await.unwrap();
    assert_eq!(result["id_bytes"], size);
}

#[tokio::test]
async fn reports_guest_allocation_failure() {
    let provider = Provider::start().await;
    let shared = provider.system1(1, 8, 1 << 20);
    let source = program(&LARGE.replace("SIZE", &(1000 * 1024).to_string()));
    let baseline = interpreter()
        .run(
            &program(SINGLE),
            LIMITS,
            Arc::clone(&shared),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let limits = Limits {
        memory_bytes: baseline.memory_bytes + 512 * 1024,
        ..LIMITS
    };
    let result = interpreter()
        .run(&source, limits, shared, CancellationToken::new())
        .await;
    assert!(
        matches!(&result, Err(RocError::OutOfMemory { diagnostics, .. }) if diagnostics.contains("cannot allocate")),
        "{result:?}"
    );
}

const OUTPUTS: &str = r#"main! = || {
    rejected = match Output.write!("{not json") {
        Ok({}) => "accepted"
        Err(OutputNotJson) => "not json"
        Err(OutputTooLarge) => "too large"
    }
    size = match System1.decide!("{}") {
        Ok(_) => 0
        Err(_) => 1048575
    }
    oversized = match Output.write!("\"${Str.repeat("x", size)}\"") {
        Ok({}) => "accepted"
        Err(OutputNotJson) => "not json"
        Err(OutputTooLarge) => "too large"
    }
    Output.write!(Json.to_str({ rejected, oversized, text: "ünïcödé" }))?
    Ok({})
}
"#;

#[tokio::test]
async fn validates_final_output() {
    let result = execute(&program(OUTPUTS), &offline()).await.unwrap();
    assert_eq!(
        result,
        json!({ "rejected": "not json", "oversized": "too large", "text": "ünïcödé" })
    );
    let missing = "main! = || {\n    Ok({})\n}\n";
    assert!(matches!(
        execute(missing, &offline()).await,
        Err(RocError::MissingOutput)
    ));
    let discarded = "main! = || {\n    _ = Output.write!(\"nope\")\n    Ok({})\n}\n";
    assert!(matches!(
        execute(discarded, &offline()).await,
        Err(RocError::OutputNotJson)
    ));
    let twice =
        "main! = || {\n    Output.write!(\"1\")?\n    Output.write!(\"2\")?\n    Ok({})\n}\n";
    assert!(matches!(
        execute(twice, &offline()).await,
        Err(RocError::MultipleOutputs)
    ));
    let failing = "main! = || {\n    Output.write!(\"[\")?\n    Ok({})\n}\n";
    assert!(matches!(
        execute(failing, &offline()).await,
        Err(RocError::OutputNotJson)
    ));
    assert!(matches!(
        execute(OVERSIZED_OUTPUT, &offline()).await,
        Err(RocError::OutputTooLarge)
    ));
}

const OVERSIZED_OUTPUT: &str = r#"main! = || {
    size = match System1.decide!("{}") {
        Ok(_) => 0
        Err(_) => 1048575
    }
    Output.write!("\"${Str.repeat("x", size)}\"")?
    Ok({})
}
"#;

#[tokio::test]
async fn isolates_system1_executions() {
    let provider = Provider::start().await;
    let shared = provider.system1(1, 1, 1 << 20);
    let first = execute(&program(SINGLE), &shared).await.unwrap();
    let broken =
        "main! = || {\n    Output.write!(\"{}\")?\n    Output.write!(\"{}\")?\n    Ok({})\n}\n";
    assert!(execute(broken, &shared).await.is_err());
    let second = execute(&program(SINGLE), &shared).await.unwrap();
    assert_eq!(first, second);
    assert_eq!(provider.received(), 2);
}

fn request(label: &str, outcome: &str) -> ValidatedRequest {
    let json = json!({
        "state": { "outcome": outcome, "label": label, "value": 0.5, "delay_ms": 0 },
        "questions": { "q": { "type": "noul", "instructions": "Decide." } },
    });
    ValidatedRequest::from_json(json.to_string().as_bytes()).unwrap()
}

fn execution(timeout: Duration) -> Execution {
    Execution {
        deadline: Instant::now() + timeout,
        timeout,
        cancellation: CancellationToken::new(),
    }
}

async fn poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> bool {
    let mut future = Some(future);
    std::future::poll_fn(|context| {
        std::task::Poll::Ready(future.take().unwrap().poll(context).is_pending())
    })
    .await
}

async fn permit_released(system1: &System1) {
    let inference = tokio::time::timeout(Duration::from_secs(1), system1.acquire())
        .await
        .expect("inference permit was not released")
        .unwrap();
    drop(inference);
}

#[tokio::test]
async fn cancellation_while_waiting_for_permit_prevents_dispatch() {
    let provider = Provider::start().await;
    let shared = provider.system1(1, 8, 1 << 20);
    let execution = execution(LIMITS.timeout);
    let held = shared.acquire().await.unwrap();
    let mut inference = std::pin::pin!(decide(&shared, &execution, Ok(request("a", "noul"))));
    assert!(poll_once(inference.as_mut()).await);
    execution.cancellation.cancel();
    drop(held);
    assert!(matches!(inference.await, Err(RocError::Cancelled)));
    assert_eq!(provider.received(), 0);
    permit_released(&shared).await;
    quick(&shared).await;
}

#[tokio::test]
async fn deadline_while_waiting_for_permit_prevents_dispatch() {
    let provider = Provider::start().await;
    let shared = provider.system1(1, 8, 1 << 20);
    let timeout = Duration::from_millis(200);
    let execution = execution(timeout);
    let held = shared.acquire().await.unwrap();
    let mut inference = std::pin::pin!(decide(&shared, &execution, Ok(request("a", "noul"))));
    assert!(poll_once(inference.as_mut()).await);
    tokio::time::sleep_until((execution.deadline + Duration::from_millis(10)).into()).await;
    drop(held);
    assert!(matches!(inference.await, Err(RocError::Timeout(t)) if t == timeout));
    assert_eq!(provider.received(), 0);
    permit_released(&shared).await;
    quick(&shared).await;
}

#[tokio::test]
async fn cancellation_terminates_entire_batch() {
    let provider = Provider::start().await;
    let shared = provider.system1(1, 8, 1 << 20);
    let execution = execution(LIMITS.timeout);
    let requests = vec![
        Ok(request("a", "noul")),
        Err(DecideError::ProviderNotConfigured),
        Ok(request("b", "noul")),
        Ok(request("c", "noul")),
    ];
    let held = shared.acquire().await.unwrap();
    let mut batch = std::pin::pin!(collect(
        &shared,
        &execution,
        requests,
        LIMITS.response_bytes
    ));
    assert!(poll_once(batch.as_mut()).await);
    execution.cancellation.cancel();
    drop(held);
    assert!(matches!(batch.await, Err(RocError::Cancelled)));
    assert_eq!(provider.received(), 0);
    permit_released(&shared).await;
    quick(&shared).await;
}

#[tokio::test]
async fn cancellation_releases_in_flight_permit() {
    let provider = Provider::start().await;
    let shared = provider.system1(1, 8, 1 << 20);
    let cancellation = CancellationToken::new();
    let run = {
        let shared = Arc::clone(&shared);
        let cancellation = cancellation.clone();
        let source = batch(&[
            r#"ask("hang", "hung", 0, 0)"#,
            r#"ask("noul", "b", 0.2, 0)"#,
        ]);
        tokio::spawn(async move {
            interpreter()
                .run(&source, LIMITS, shared, cancellation)
                .await
        })
    };
    provider
        .wait_for(|fixture| fixture.received.load(Ordering::SeqCst) == 1)
        .await;
    cancellation.cancel();
    assert!(matches!(run.await.unwrap(), Err(RocError::Cancelled)));
    provider
        .wait_for(|fixture| fixture.dropped.load(Ordering::SeqCst) == 1)
        .await;
    assert_eq!(provider.received(), 1);
    permit_released(&shared).await;
    quick(&shared).await;
}

#[tokio::test]
async fn rejects_responses_over_budget_during_collection() {
    let provider = Provider::start().await;
    let shared = provider.system1(2, 8, 1 << 20);
    let limit = 512 * 1024;
    let requests = vec![
        Ok(request("hung", "hang")),
        Ok(request(&(600 * 1024).to_string(), "large")),
    ];
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        collect(&shared, &execution(LIMITS.timeout), requests, limit),
    )
    .await
    .expect("collection waited for the remaining batch");
    assert!(
        matches!(result, Err(RocError::ResponseTooLarge(l)) if l == limit),
        "{result:?}"
    );
    provider
        .wait_for(|fixture| fixture.dropped.load(Ordering::SeqCst) == 1)
        .await;
    assert_eq!(provider.received(), 2);
    permit_released(&shared).await;
    quick(&shared).await;
}

#[tokio::test]
async fn enforces_exact_response_budget() {
    let failed = DecideError::ProviderNotConfigured;
    let frame =
        1 + 2 * FRAME_HEADER_BYTES + failed.kind().len() + diagnostic::message(&failed).len();
    let exact = FRAME_HEADER_BYTES + 2 * frame;
    let requests = || {
        vec![
            Err(DecideError::ProviderNotConfigured),
            Err(DecideError::ProviderNotConfigured),
        ]
    };
    let shared = offline();
    let execution = execution(LIMITS.timeout);
    let response = collect(&shared, &execution, requests(), exact)
        .await
        .unwrap();
    assert_eq!(response.len(), exact);
    assert_eq!(response[..FRAME_HEADER_BYTES], 2u32.to_le_bytes());
    let result = collect(&shared, &execution, requests(), exact - 1).await;
    assert!(matches!(result, Err(RocError::ResponseTooLarge(l)) if l == exact - 1));
}

type ErrorCheck = fn(&RocError) -> bool;
type OutputCheck = fn(&Result<Output, RocError>) -> bool;

fn synthetic(data: &str, body: &str) -> Interpreter {
    let wat = format!(
        r#"(module
  (import "env" "system1_request" (func $request (param i32 i32) (result i32)))
  (import "env" "system1_response" (func $response (param i32 i32) (result i32)))
  (import "env" "output_write" (func $output (param i32 i32) (result i32)))
  (memory (export "memory") 32)
  (data (i32.const 0) "{data}")
  (func (export "init"))
  (func (export "allocateBuffer") (param i32) (result i32) (i32.const 65536))
  (func (export "compileAndRun") (param i32 i32) (result i32) {body}))"#
    );
    Interpreter::new(&engine().unwrap(), wat.as_bytes()).unwrap()
}

async fn run_synthetic(data: &str, body: &str) -> Result<Output, RocError> {
    synthetic(data, body)
        .run("", LIMITS, offline(), CancellationToken::new())
        .await
}

#[tokio::test]
async fn rejects_malformed_abi_use() {
    const EMPTY: &str = r"\00\00\00\00";
    let request = "(drop (call $request (i32.const 0) (i32.const 4)))";
    let cases: [(&str, String, ErrorCheck); 11] = [
        (
            EMPTY,
            "(drop (call $request (i32.const 4294967280) (i32.const 16))) (i32.const 0)".into(),
            |error| matches!(error, RocError::InvalidMemoryAccess { .. }),
        ),
        (
            EMPTY,
            "(drop (call $request (i32.const 4294967280) (i32.const 2147483647))) (i32.const 0)"
                .into(),
            |error| matches!(error, RocError::RequestTooLarge),
        ),
        (
            r"\02\00\00\00\01\00\00\00x",
            "(drop (call $request (i32.const 0) (i32.const 9))) (i32.const 0)".into(),
            |error| matches!(error, RocError::MalformedRequest),
        ),
        (
            r"\00\00\00\00\00",
            "(drop (call $request (i32.const 0) (i32.const 5))) (i32.const 0)".into(),
            |error| matches!(error, RocError::MalformedRequest),
        ),
        (
            r"\00\10\00\00",
            "(drop (call $request (i32.const 0) (i32.const 4))) (i32.const 0)".into(),
            |error| matches!(error, RocError::TooManyRequests),
        ),
        (
            r"\01\00\00\00\01\00\00\00\ff",
            "(drop (call $request (i32.const 0) (i32.const 9))) (i32.const 0)".into(),
            |error| matches!(error, RocError::InvalidUtf8 { .. }),
        ),
        (
            EMPTY,
            "(drop (call $response (i32.const 64) (i32.const 4))) (i32.const 0)".into(),
            |error| matches!(error, RocError::ResponseProtocol(_)),
        ),
        (
            EMPTY,
            format!("{request} {request} (i32.const 0)"),
            |error| matches!(error, RocError::ResponseProtocol(_)),
        ),
        (
            EMPTY,
            format!(
                "{request} (drop (call $response (i32.const 64) (i32.const 4))) (drop (call $response (i32.const 64) (i32.const 4))) (i32.const 0)"
            ),
            |error| matches!(error, RocError::ResponseProtocol(_)),
        ),
        (
            EMPTY,
            format!("{request} (drop (call $response (i32.const 64) (i32.const 3))) (i32.const 0)"),
            |error| matches!(error, RocError::ResponseProtocol(_)),
        ),
        (
            EMPTY,
            format!(
                "{request} (drop (call $response (i32.const 2097150) (i32.const 4))) (i32.const 0)"
            ),
            |error| matches!(error, RocError::InvalidMemoryAccess { .. }),
        ),
    ];
    for (data, body, expected) in cases {
        let result = run_synthetic(data, &body).await;
        assert!(result.as_ref().is_err_and(expected), "{body}: {result:?}");
    }
}

#[tokio::test]
async fn consumes_responses_exactly_once() {
    let body = "(drop (call $request (i32.const 0) (i32.const 4))) (call $response (i32.const 64) (i32.const 4)) (drop) (drop (call $request (i32.const 0) (i32.const 4))) (drop (call $response (i32.const 64) (i32.const 4))) (i32.load (i32.const 64))";
    let output = run_synthetic(r"\00\00\00\00", body).await;
    assert!(matches!(output, Err(RocError::MissingOutput)), "{output:?}");
}

#[tokio::test]
async fn validates_output_abi() {
    let cases: [(&str, &str, OutputCheck); 4] = [
        (
            "{}",
            "(drop (call $output (i32.const 4294967290) (i32.const 10))) (i32.const 0)",
            |result| matches!(result, Err(RocError::InvalidMemoryAccess { .. })),
        ),
        (
            "{}",
            "(drop (call $output (i32.const 0) (i32.const 2))) (drop (call $output (i32.const 0) (i32.const 2))) (i32.const 0)",
            |result| matches!(result, Err(RocError::MultipleOutputs)),
        ),
        (
            "{x",
            "(call $output (i32.const 0) (i32.const 2))",
            |result| matches!(result, Err(RocError::OutputNotJson)),
        ),
        (
            "{}",
            "(drop (call $output (i32.const 0) (i32.const 1048577))) (i32.const 1)",
            |result| matches!(result, Err(RocError::OutputTooLarge)),
        ),
    ];
    for (data, body, expected) in cases {
        let result = run_synthetic(data, body).await;
        assert!(expected(&result), "{body}: {result:?}");
    }
    let accepted = run_synthetic(
        "{\\22ok\\22:true}",
        "(call $output (i32.const 0) (i32.const 11))",
    )
    .await
    .unwrap();
    assert_eq!(accepted.result, json!({ "ok": true }));
}

#[tokio::test]
async fn recovers_after_abi_failure() {
    let request = "(drop (call $request (i32.const 0) (i32.const 4)))";
    let stale = run_synthetic(
        r"\00\00\00\00",
        &format!("{request} {request} (i32.const 0)"),
    )
    .await;
    assert!(matches!(stale, Err(RocError::ResponseProtocol(_))));
    let result = execute(&program(OUTPUTS), &offline()).await.unwrap();
    assert_eq!(result["rejected"], "not json");
}

#[tokio::test]
#[ignore = "measurement; run with --ignored --nocapture"]
async fn measurements() {
    let started = Instant::now();
    let interpreter = Interpreter::load().unwrap();
    let compile = started.elapsed();
    let mut store = interpreter
        .store(
            LIMITS,
            offline(),
            CancellationToken::new(),
            Instant::now() + LIMITS.timeout,
        )
        .unwrap();
    let started = Instant::now();
    let instance = interpreter.pre.instantiate_async(&mut store).await.unwrap();
    let init: TypedFunc<(), ()> = instance.get_typed_func(&mut store, "init").unwrap();
    init.call_async(&mut store, ()).await.unwrap();
    let instantiate = started.elapsed();
    drop(store);
    let time = async |source: &str, limits: Limits, system1: Arc<System1>| {
        let started = Instant::now();
        let output = interpreter
            .run(source, limits, system1, CancellationToken::new())
            .await;
        (started.elapsed(), output)
    };
    let (pure_cold, _) = time(HELLO, LIMITS, offline()).await;
    let (pure_warm, pure) = time(HELLO, LIMITS, offline()).await;
    let pure = pure.unwrap();
    let one = program(&REPEATED.replace("COUNT", "1"));
    let thousand = program(&REPEATED.replace("COUNT", "1001"));
    let (one_call, one_output) = time(&one, LIMITS, offline()).await;
    let (many_calls, many_output) = time(&thousand, LIMITS, offline()).await;
    let (one_output, many_output) = (one_output.unwrap(), many_output.unwrap());
    let fuel = 200_000_000_000;
    let spin = Limits {
        fuel,
        timeout: Duration::from_secs(120),
        ..LIMITS
    };
    let (exhausted, result) = time(SPIN_OFFLINE, spin, offline()).await;
    assert!(
        matches!(result, Err(RocError::FuelExhausted(_))),
        "{result:?}"
    );
    let provider = Provider::start().await;
    let (sequential, _) = time(
        &program(SEQUENTIAL),
        LIMITS,
        provider.system1(8, 8, 1 << 20),
    )
    .await;
    let (concurrent, _) = time(
        &program(CONCURRENT),
        LIMITS,
        provider.system1(8, 8, 1 << 20),
    )
    .await;
    eprintln!("embedded interpreter: {} bytes", INTERPRETER.len());
    eprintln!("module compilation: {compile:?}");
    eprintln!("fresh store + instance + init: {instantiate:?}");
    eprintln!(
        "trivial program: first {pure_cold:?}, repeated {pure_warm:?}, fuel {}",
        pure.fuel_consumed
    );
    eprintln!(
        "hosted round trip without inference: {:?} and {} fuel per call",
        many_calls.saturating_sub(one_call) / 1000,
        (many_output.fuel_consumed - one_output.fuel_consumed) / 1000
    );
    eprintln!(
        "fuel rate: {fuel} fuel exhausted after {exhausted:?} ({} M/s)",
        fuel / u64::try_from(exhausted.as_millis()).unwrap() / 1000
    );
    eprintln!(
        "provider fixture delays 400+100+300+200 ms: sequential {sequential:?}, concurrent {concurrent:?}"
    );
    eprintln!(
        "guest linear memory: minimum {} bytes, after 1 hosted call {} bytes, after 1001 hosted calls {} bytes",
        interpreter.minimum_memory_bytes(),
        one_output.memory_bytes,
        many_output.memory_bytes
    );
}
