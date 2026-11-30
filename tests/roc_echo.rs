use std::sync::OnceLock;
use std::time::{Duration, Instant};

use wasmtime::{
    Caller, Config, Engine, ExternType, FuncType, InstancePre, Linker, Module, Store, StoreLimits,
    StoreLimitsBuilder, Trap, TypedFunc, ValType,
};

const MAX_SOURCE_BYTES: usize = 64 * 1024;
const IMPORTS: [&str; 2] = ["js_echo", "js_stderr"];
const COMPILATION_FAILED: u8 = 255;
const HELLO: &str = "main! = |_args| {\n    echo!(\"Hello from Roc\")\n    Ok({})\n}\n";
const COMPUTE: &str = r#"fib = |n| if n < 2 n else fib(n - 1) + fib(n - 2)

main! = |_args| {
    numbers : List(I64)
    numbers = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
    squares = numbers.keep_if(|n| n % 2 == 0).map(|n| n * n)
    total = squares.fold(0, |acc, n| acc + n)
    count : I64
    count = 20
    echo!("sum=${total.to_str()} fib=${fib(count).to_str()}")
    Ok({})
}
"#;
const ILL_TYPED: &str = "main! = |_args| {\n    echo!(1 + \"two\")\n    Ok({})\n}\n";
const MALFORMED: &str = "main! = |_args| {\n    echo!(\"unterminated\n    Ok({\n";

#[derive(Debug, thiserror::Error)]
enum RocError {
    #[error("Roc source is {0} bytes, more than the {MAX_SOURCE_BYTES} byte limit")]
    SourceTooLarge(usize),
    #[error("the interpreter could not allocate {0} bytes of guest memory")]
    GuestAllocation(usize),
    #[error("guest memory access at {ptr} with length {len} is out of bounds")]
    InvalidMemoryAccess { ptr: u32, len: u32 },
    #[error("{stream} is not valid UTF-8")]
    InvalidUtf8 { stream: &'static str },
    #[error("unexpected {kind} {name}")]
    UnexpectedInterface { kind: &'static str, name: String },
    #[error("failed to compile the interpreter: {0}")]
    Compile(wasmtime::Error),
    #[error("failed to instantiate the interpreter: {0}")]
    Instantiate(wasmtime::Error),
    #[error("guest trapped: {trap}")]
    Trap { trap: Trap, stderr: String },
    #[error("guest ran out of fuel")]
    FuelExhausted,
    #[error("{stream} exceeds the {limit} byte limit")]
    OutputLimit { stream: &'static str, limit: usize },
    #[error("Roc program failed with exit code {exit_code}")]
    Failed {
        exit_code: u8,
        stdout: String,
        stderr: String,
    },
}

#[derive(Clone, Copy)]
struct Limits {
    memory_bytes: usize,
    fuel: u64,
    stdout_bytes: usize,
    stderr_bytes: usize,
}

const LIMITS: Limits = Limits {
    memory_bytes: 256 * 1024 * 1024,
    fuel: 50_000_000_000,
    stdout_bytes: 64 * 1024,
    stderr_bytes: 256 * 1024,
};

struct Host {
    limits: Limits,
    store_limits: StoreLimits,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Debug)]
struct Output {
    stdout: String,
    stderr: String,
    fuel_consumed: u64,
    initial_memory_bytes: usize,
    final_memory_bytes: usize,
}

struct Interpreter {
    pre: InstancePre<Host>,
}

impl Interpreter {
    fn new(engine: &Engine, wasm: &[u8]) -> Result<Self, RocError> {
        let module = Module::new(engine, wasm).map_err(RocError::Compile)?;
        let output = FuncType::new(engine, [ValType::I32, ValType::I32], []);
        for import in module.imports() {
            let expected = import.module() == "env"
                && IMPORTS.contains(&import.name())
                && matches!(import.ty(), ExternType::Func(ty) if FuncType::eq(&ty, &output));
            if !expected {
                return Err(RocError::UnexpectedInterface {
                    kind: "import",
                    name: format!("{}.{}", import.module(), import.name()),
                });
            }
        }
        let mut linker = Linker::new(engine);
        linker
            .func_wrap("env", "js_echo", |caller: Caller<'_, Host>, ptr, len| {
                capture(caller, ptr, len, Stream::Stdout)
            })
            .and_then(|linker| {
                linker.func_wrap("env", "js_stderr", |caller: Caller<'_, Host>, ptr, len| {
                    capture(caller, ptr, len, Stream::Stderr)
                })
            })
            .map_err(RocError::Instantiate)?;
        let pre = linker
            .instantiate_pre(&module)
            .map_err(RocError::Instantiate)?;
        Ok(Self { pre })
    }

    fn store(&self, limits: Limits) -> Result<Store<Host>, RocError> {
        let mut store = Store::new(
            self.pre.module().engine(),
            Host {
                limits,
                store_limits: StoreLimitsBuilder::new()
                    .memory_size(limits.memory_bytes)
                    .instances(1)
                    .memories(1)
                    .tables(1)
                    .build(),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        );
        store.limiter(|host| &mut host.store_limits);
        store.set_fuel(limits.fuel).map_err(RocError::Instantiate)?;
        Ok(store)
    }

    fn run(&self, source: &str, limits: Limits) -> Result<Output, RocError> {
        if source.len() > MAX_SOURCE_BYTES {
            return Err(RocError::SourceTooLarge(source.len()));
        }
        let mut store = self.store(limits)?;
        let instance = self
            .pre
            .instantiate(&mut store)
            .map_err(RocError::Instantiate)?;
        let memory =
            instance
                .get_memory(&mut store, "memory")
                .ok_or(RocError::UnexpectedInterface {
                    kind: "export",
                    name: "memory".to_owned(),
                })?;
        let initial_memory_bytes = memory.data_size(&store);
        let init: TypedFunc<(), ()> = typed(&instance, &mut store, "init")?;
        let allocate_buffer: TypedFunc<u32, u32> = typed(&instance, &mut store, "allocateBuffer")?;
        let compile_and_run: TypedFunc<(u32, u32), u32> =
            typed(&instance, &mut store, "compileAndRun")?;
        init.call(&mut store, ())
            .map_err(|error| fault(error, &store))?;
        let len =
            u32::try_from(source.len()).map_err(|_| RocError::SourceTooLarge(source.len()))?;
        let ptr = allocate_buffer
            .call(&mut store, len)
            .map_err(|error| fault(error, &store))?;
        if ptr == 0 {
            return Err(RocError::GuestAllocation(source.len()));
        }
        memory
            .write(&mut store, ptr as usize, source.as_bytes())
            .map_err(|_| RocError::InvalidMemoryAccess { ptr, len })?;
        let exit_code = compile_and_run
            .call(&mut store, (ptr, len))
            .map_err(|error| fault(error, &store))?;
        let fuel_consumed = limits.fuel - store.get_fuel().map_err(RocError::Instantiate)?;
        let final_memory_bytes = memory.data_size(&store);
        let host = store.into_data();
        let stdout = String::from_utf8(host.stdout)
            .map_err(|_| RocError::InvalidUtf8 { stream: "stdout" })?;
        let stderr = String::from_utf8(host.stderr)
            .map_err(|_| RocError::InvalidUtf8 { stream: "stderr" })?;
        match u8::try_from(exit_code) {
            Ok(0) => Ok(Output {
                stdout,
                stderr,
                fuel_consumed,
                initial_memory_bytes,
                final_memory_bytes,
            }),
            Ok(exit_code) => Err(RocError::Failed {
                exit_code,
                stdout,
                stderr,
            }),
            Err(_) => Err(RocError::UnexpectedInterface {
                kind: "exit code",
                name: exit_code.to_string(),
            }),
        }
    }
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

fn capture(
    mut caller: Caller<'_, Host>,
    ptr: u32,
    len: u32,
    stream: Stream,
) -> wasmtime::Result<()> {
    let memory = caller
        .get_export("memory")
        .and_then(wasmtime::Extern::into_memory)
        .ok_or_else(|| {
            wasmtime::Error::new(RocError::UnexpectedInterface {
                kind: "export",
                name: "memory".to_owned(),
            })
        })?;
    let (data, host) = memory.data_and_store_mut(&mut caller);
    let bytes = data
        .get(ptr as usize..)
        .and_then(|rest| rest.get(..len as usize))
        .ok_or(RocError::InvalidMemoryAccess { ptr, len })?;
    let (buffer, limit, name) = match stream {
        Stream::Stdout => (&mut host.stdout, host.limits.stdout_bytes, "stdout"),
        Stream::Stderr => (&mut host.stderr, host.limits.stderr_bytes, "stderr"),
    };
    if bytes.len() > limit - buffer.len() {
        return Err(wasmtime::Error::new(RocError::OutputLimit {
            stream: name,
            limit,
        }));
    }
    buffer.extend_from_slice(bytes);
    Ok(())
}

fn typed<Params, Results>(
    instance: &wasmtime::Instance,
    store: &mut Store<Host>,
    name: &str,
) -> Result<TypedFunc<Params, Results>, RocError>
where
    Params: wasmtime::WasmParams,
    Results: wasmtime::WasmResults,
{
    instance
        .get_typed_func(store, name)
        .map_err(|_| RocError::UnexpectedInterface {
            kind: "export",
            name: name.to_owned(),
        })
}

fn fault(error: wasmtime::Error, store: &Store<Host>) -> RocError {
    let error = match error.downcast::<RocError>() {
        Ok(error) => return error,
        Err(error) => error,
    };
    match error.downcast_ref::<Trap>() {
        Some(Trap::OutOfFuel) => RocError::FuelExhausted,
        Some(&trap) => RocError::Trap {
            trap,
            stderr: String::from_utf8_lossy(&store.data().stderr).into_owned(),
        },
        None => RocError::Instantiate(error),
    }
}

fn engine() -> Engine {
    let mut config = Config::new();
    config.consume_fuel(true);
    Engine::new(&config).expect("Wasmtime engine configuration is valid")
}

fn artifact() -> Vec<u8> {
    let path = std::env::var_os("ROC_ECHO_WASM")
        .expect("ROC_ECHO_WASM must point to the Roc 0.1.0 echo.wasm; run inside `nix develop`");
    std::fs::read(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

fn interpreter() -> &'static Interpreter {
    static INTERPRETER: OnceLock<Interpreter> = OnceLock::new();
    INTERPRETER.get_or_init(|| Interpreter::new(&engine(), &artifact()).unwrap())
}

fn run(source: &str) -> Result<Output, RocError> {
    interpreter().run(source, LIMITS)
}

fn failure(source: &str) -> (u8, String, String) {
    match run(source) {
        Err(RocError::Failed {
            exit_code,
            stdout,
            stderr,
        }) => (exit_code, stdout, stderr),
        other => panic!("expected a Roc failure, got {other:?}"),
    }
}

#[test]
fn prints_hello() {
    let output = run(HELLO).unwrap();
    assert_eq!(output.stdout, "Hello from Roc");
    assert_eq!(output.stderr, "");
}

#[test]
fn computes_in_roc() {
    let output = run(COMPUTE).unwrap();
    assert_eq!(output.stdout, "sum=220 fib=6765");
    let changed = run(&COMPUTE.replace("count = 20", "count = 21")).unwrap();
    assert_eq!(changed.stdout, "sum=220 fib=10946");
}

#[test]
fn rejects_ill_typed_program() {
    let (exit_code, stdout, stderr) = failure(ILL_TYPED);
    assert_eq!(exit_code, COMPILATION_FAILED);
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("TYPE MISMATCH") || stderr.contains("type mismatch"),
        "{stderr}"
    );
}

#[test]
fn reports_syntax_errors() {
    let (exit_code, stdout, stderr) = failure(MALFORMED);
    assert_eq!(exit_code, COMPILATION_FAILED);
    assert_eq!(stdout, "");
    assert!(stderr.contains("unclosed string"), "{stderr}");
}

#[test]
fn isolates_executions() {
    let first = run(&HELLO.replace("Hello from Roc", "first")).unwrap();
    let (_, _, diagnostics) = failure(ILL_TYPED);
    let second = run(&HELLO.replace("Hello from Roc", "second")).unwrap();
    assert_eq!(first.stdout, "first");
    assert_eq!(second.stdout, "second");
    assert_eq!(second.stderr, "");
    assert!(!diagnostics.contains("first"));
    assert_eq!(first.final_memory_bytes, second.final_memory_bytes);
}

#[test]
fn recovers_after_failure() {
    failure(MALFORMED);
    assert_eq!(run(HELLO).unwrap().stdout, "Hello from Roc");
}

#[test]
fn rejects_oversized_source() {
    let source = format!("{HELLO}#{}", "x".repeat(MAX_SOURCE_BYTES));
    assert!(matches!(run(&source), Err(RocError::SourceTooLarge(len)) if len == source.len()));
}

#[test]
fn rejects_excess_output() {
    let limits = Limits {
        stdout_bytes: 8,
        ..LIMITS
    };
    let result = interpreter().run(HELLO, limits);
    assert!(
        matches!(
            result,
            Err(RocError::OutputLimit {
                stream: "stdout",
                limit: 8
            })
        ),
        "{result:?}"
    );
}

#[test]
fn stops_when_fuel_runs_out() {
    let limits = Limits {
        fuel: 1_000_000,
        ..LIMITS
    };
    let result = interpreter().run(HELLO, limits);
    assert!(matches!(result, Err(RocError::FuelExhausted)), "{result:?}");
}

#[test]
fn memory_limit_prevents_instantiation() {
    let limits = Limits {
        memory_bytes: 128 * 1024 * 1024,
        ..LIMITS
    };
    let result = interpreter().run(HELLO, limits);
    assert!(
        matches!(result, Err(RocError::Instantiate(_))),
        "{result:?}"
    );
}

#[test]
fn measurements() {
    let wasm = artifact();
    let engine = engine();
    let started = Instant::now();
    let module = Module::new(&engine, &wasm).unwrap();
    let compile = started.elapsed();
    drop(module);
    let interpreter = Interpreter::new(&engine, &wasm).unwrap();
    let mut store = interpreter.store(LIMITS).unwrap();
    let started = Instant::now();
    let instance = interpreter.pre.instantiate(&mut store).unwrap();
    let init: TypedFunc<(), ()> = instance.get_typed_func(&mut store, "init").unwrap();
    init.call(&mut store, ()).unwrap();
    let instantiate = started.elapsed();
    let time = |source: &str| -> (Duration, Output) {
        let started = Instant::now();
        let output = interpreter.run(source, LIMITS).unwrap();
        (started.elapsed(), output)
    };
    let (trivial_cold, _) = time(HELLO);
    let (trivial, hello) = time(HELLO);
    let (compute, computed) = time(COMPUTE);
    eprintln!("decompressed artifact: {} bytes", wasm.len());
    eprintln!("module compilation (cold): {compile:?}");
    eprintln!("instantiation + init: {instantiate:?}");
    eprintln!(
        "trivial program: first {trivial_cold:?}, repeated {trivial:?}, fuel {}",
        hello.fuel_consumed
    );
    eprintln!(
        "pure computation: {compute:?}, fuel {}",
        computed.fuel_consumed
    );
    eprintln!(
        "guest linear memory: initial {} bytes, after execution {} bytes",
        hello.initial_memory_bytes, hello.final_memory_bytes
    );
}
