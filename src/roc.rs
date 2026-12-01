use std::cell::Cell;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio_util::sync::CancellationToken;
use wasmtime::{
    Caller, Config, Engine, ExternType, FuncType, InstancePre, Linker, Memory, Module, Store,
    StoreLimits, StoreLimitsBuilder, Trap, TypedFunc, ValType,
};

use crate::decisions::ValidatedRequest;
use crate::diagnostic;
use crate::js::MAX_EXECUTE_RESULT_BYTES;
use crate::system1::{Budget, DecideError, System1};

pub(super) const MAX_SOURCE_BYTES: usize = 64 * 1024;
const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_BATCH_REQUESTS: usize = 256;
const YIELD_FUEL: u64 = 1_000_000;
const OUTPUT_ACCEPTED: u32 = 0;
const OUTPUT_NOT_JSON: u32 = 1;
const OUTPUT_TOO_LARGE: u32 = 2;
const DECISION_FAILED: u8 = 0;
const DECISION_SUCCEEDED: u8 = 1;
const FRAME_HEADER_BYTES: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Signature {
    Write,
    Call,
}

const IMPORTS: [(&str, Signature); 6] = [
    ("js_echo", Signature::Write),
    ("js_stderr", Signature::Write),
    ("diagnostic_write", Signature::Write),
    ("output_write", Signature::Call),
    ("system1_request", Signature::Call),
    ("system1_response", Signature::Call),
];

#[derive(Debug, thiserror::Error)]
pub(super) enum RocError {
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
    Trap { trap: Trap, diagnostics: String },
    #[error("guest ran out of fuel")]
    FuelExhausted,
    #[error("{stream} exceeds the {limit} byte limit")]
    OutputLimit { stream: &'static str, limit: usize },
    #[error("Roc program failed with exit code {exit_code}")]
    Failed {
        exit_code: u8,
        stdout: String,
        diagnostics: String,
    },
    #[error("execution exceeded the {}ms deadline", .0.as_millis())]
    Timeout(Duration),
    #[error("execution cancelled")]
    Cancelled,
    #[error("decision request envelope exceeds the {MAX_REQUEST_BYTES} byte limit")]
    RequestTooLarge,
    #[error("decision batch exceeds {MAX_BATCH_REQUESTS} requests")]
    TooManyRequests,
    #[error("decision request envelope is malformed")]
    MalformedRequest,
    #[error("decision responses exceed the {0} byte limit")]
    ResponseTooLarge(usize),
    #[error("decision response protocol violated: {0}")]
    ResponseProtocol(&'static str),
    #[error("no final output; call Output.write! exactly once")]
    MissingOutput,
    #[error("Output.write! accepted a final result more than once")]
    MultipleOutputs,
}

#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub(super) timeout: Duration,
    pub(super) memory_bytes: usize,
    pub(super) fuel: u64,
    pub(super) stdout_bytes: usize,
    pub(super) diagnostics_bytes: usize,
    pub(super) response_bytes: usize,
}

pub(super) const LIMITS: Limits = Limits {
    timeout: Duration::from_secs(30),
    memory_bytes: 256 * 1024 * 1024,
    fuel: 50_000_000_000,
    stdout_bytes: 64 * 1024,
    diagnostics_bytes: 256 * 1024,
    response_bytes: 16 * 1024 * 1024,
};

#[derive(Clone)]
struct Execution {
    deadline: Instant,
    timeout: Duration,
    cancellation: CancellationToken,
}

pub(super) struct Host {
    limits: Limits,
    store_limits: StoreLimits,
    execution: Execution,
    system1: Arc<System1>,
    budget: Cell<Budget>,
    pending: Option<Vec<u8>>,
    output: Option<serde_json::Value>,
    stdout: Vec<u8>,
    diagnostics: Vec<u8>,
}

#[derive(Debug)]
pub(super) struct Output {
    pub(super) stdout: String,
    pub(super) diagnostics: String,
    pub(super) result: Option<serde_json::Value>,
    pub(super) fuel_consumed: u64,
    pub(super) initial_memory_bytes: usize,
    pub(super) final_memory_bytes: usize,
}

impl Output {
    pub(super) fn into_result(self) -> Result<serde_json::Value, RocError> {
        self.result.ok_or(RocError::MissingOutput)
    }
}

pub(super) struct Interpreter {
    pre: InstancePre<Host>,
}

impl Execution {
    fn check(&self) -> Result<(), RocError> {
        if self.cancellation.is_cancelled() {
            Err(RocError::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(RocError::Timeout(self.timeout))
        } else {
            Ok(())
        }
    }
}

impl Interpreter {
    pub(super) fn new(engine: &Engine, wasm: &[u8]) -> Result<Self, RocError> {
        let module = Module::new(engine, wasm).map_err(RocError::Compile)?;
        let write = FuncType::new(engine, [ValType::I32, ValType::I32], []);
        let call = FuncType::new(engine, [ValType::I32, ValType::I32], [ValType::I32]);
        for import in module.imports() {
            let signature = IMPORTS
                .iter()
                .find(|(name, _)| import.module() == "env" && import.name() == *name)
                .map(|&(_, signature)| match signature {
                    Signature::Write => &write,
                    Signature::Call => &call,
                });
            let expected = matches!(
                (import.ty(), signature),
                (ExternType::Func(ty), Some(expected)) if FuncType::eq(&ty, expected)
            );
            if !expected {
                return Err(RocError::UnexpectedInterface {
                    kind: "import",
                    name: format!("{}.{}", import.module(), import.name()),
                });
            }
        }
        let mut linker = Linker::new(engine);
        link(&mut linker).map_err(RocError::Instantiate)?;
        let pre = linker
            .instantiate_pre(&module)
            .map_err(RocError::Instantiate)?;
        Ok(Self { pre })
    }

    pub(super) fn store(
        &self,
        limits: Limits,
        system1: Arc<System1>,
        cancellation: CancellationToken,
        deadline: Instant,
    ) -> Result<Store<Host>, RocError> {
        let budget = Cell::new(system1.budget());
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
                execution: Execution {
                    deadline,
                    timeout: limits.timeout,
                    cancellation,
                },
                system1,
                budget,
                pending: None,
                output: None,
                stdout: Vec::new(),
                diagnostics: Vec::new(),
            },
        );
        store.limiter(|host| &mut host.store_limits);
        store.set_fuel(limits.fuel).map_err(RocError::Instantiate)?;
        store
            .fuel_async_yield_interval(Some(YIELD_FUEL))
            .map_err(RocError::Instantiate)?;
        Ok(store)
    }

    pub(super) async fn run(
        &self,
        source: &str,
        limits: Limits,
        system1: Arc<System1>,
        cancellation: CancellationToken,
    ) -> Result<Output, RocError> {
        let deadline = Instant::now() + limits.timeout;
        let work = self.execute(source, limits, system1, cancellation.clone(), deadline);
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(RocError::Cancelled),
            result = tokio::time::timeout_at(deadline.into(), work) => {
                result.unwrap_or(Err(RocError::Timeout(limits.timeout)))
            }
        }
    }

    async fn execute(
        &self,
        source: &str,
        limits: Limits,
        system1: Arc<System1>,
        cancellation: CancellationToken,
        deadline: Instant,
    ) -> Result<Output, RocError> {
        if source.len() > MAX_SOURCE_BYTES {
            return Err(RocError::SourceTooLarge(source.len()));
        }
        let mut store = self.store(limits, system1, cancellation, deadline)?;
        let instance = self
            .pre
            .instantiate_async(&mut store)
            .await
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
        init.call_async(&mut store, ())
            .await
            .map_err(|error| fault(error, &store))?;
        let len =
            u32::try_from(source.len()).map_err(|_| RocError::SourceTooLarge(source.len()))?;
        let ptr = allocate_buffer
            .call_async(&mut store, len)
            .await
            .map_err(|error| fault(error, &store))?;
        if ptr == 0 {
            return Err(RocError::GuestAllocation(source.len()));
        }
        memory
            .write(&mut store, ptr as usize, source.as_bytes())
            .map_err(|_| RocError::InvalidMemoryAccess { ptr, len })?;
        let exit_code = compile_and_run
            .call_async(&mut store, (ptr, len))
            .await
            .map_err(|error| fault(error, &store))?;
        let fuel_consumed = limits.fuel - store.get_fuel().map_err(RocError::Instantiate)?;
        let final_memory_bytes = memory.data_size(&store);
        let host = store.into_data();
        let stdout = String::from_utf8(host.stdout)
            .map_err(|_| RocError::InvalidUtf8 { stream: "stdout" })?;
        let diagnostics =
            String::from_utf8(host.diagnostics).map_err(|_| RocError::InvalidUtf8 {
                stream: "diagnostics",
            })?;
        match u8::try_from(exit_code) {
            Ok(0) => host.execution.check().map(|()| Output {
                stdout,
                diagnostics,
                result: host.output,
                fuel_consumed,
                initial_memory_bytes,
                final_memory_bytes,
            }),
            Ok(exit_code) => Err(RocError::Failed {
                exit_code,
                stdout,
                diagnostics,
            }),
            Err(_) => Err(RocError::UnexpectedInterface {
                kind: "exit code",
                name: exit_code.to_string(),
            }),
        }
    }
}

fn link(linker: &mut Linker<Host>) -> wasmtime::Result<()> {
    linker.func_wrap("env", "js_echo", |caller: Caller<'_, Host>, ptr, len| {
        capture(caller, ptr, len, Stream::Stdout)
    })?;
    for name in ["js_stderr", "diagnostic_write"] {
        linker.func_wrap("env", name, |caller: Caller<'_, Host>, ptr, len| {
            capture(caller, ptr, len, Stream::Diagnostics)
        })?;
    }
    linker.func_wrap("env", "output_write", output_write)?;
    linker.func_wrap_async(
        "env",
        "system1_request",
        |mut caller: Caller<'_, Host>, (ptr, len): (u32, u32)| {
            Box::new(async move { Ok(system1_request(&mut caller, ptr, len).await?) })
        },
    )?;
    linker.func_wrap("env", "system1_response", system1_response)?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Diagnostics,
}

fn memory(caller: &mut Caller<'_, Host>) -> Result<Memory, RocError> {
    caller
        .get_export("memory")
        .and_then(wasmtime::Extern::into_memory)
        .ok_or_else(|| RocError::UnexpectedInterface {
            kind: "export",
            name: "memory".to_owned(),
        })
}

fn guest_slice(data: &[u8], ptr: u32, len: u32) -> Result<&[u8], RocError> {
    data.get(ptr as usize..)
        .and_then(|rest| rest.get(..len as usize))
        .ok_or(RocError::InvalidMemoryAccess { ptr, len })
}

fn capture(
    mut caller: Caller<'_, Host>,
    ptr: u32,
    len: u32,
    stream: Stream,
) -> wasmtime::Result<()> {
    let memory = memory(&mut caller)?;
    let (data, host) = memory.data_and_store_mut(&mut caller);
    let bytes = guest_slice(data, ptr, len)?;
    let (buffer, limit, name) = match stream {
        Stream::Stdout => (&mut host.stdout, host.limits.stdout_bytes, "stdout"),
        Stream::Diagnostics => (
            &mut host.diagnostics,
            host.limits.diagnostics_bytes,
            "diagnostics",
        ),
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

fn output_write(mut caller: Caller<'_, Host>, ptr: u32, len: u32) -> wasmtime::Result<u32> {
    if caller.data().output.is_some() {
        return Err(wasmtime::Error::new(RocError::MultipleOutputs));
    }
    let memory = memory(&mut caller)?;
    let (data, host) = memory.data_and_store_mut(&mut caller);
    let bytes = guest_slice(data, ptr, len)?;
    if bytes.len() > MAX_EXECUTE_RESULT_BYTES {
        return Ok(OUTPUT_TOO_LARGE);
    }
    match serde_json::from_slice(bytes) {
        Ok(value) => {
            host.output = Some(value);
            Ok(OUTPUT_ACCEPTED)
        }
        Err(_) => Ok(OUTPUT_NOT_JSON),
    }
}

async fn system1_request(
    caller: &mut Caller<'_, Host>,
    ptr: u32,
    len: u32,
) -> Result<u32, RocError> {
    caller.data().execution.check()?;
    if caller.data().pending.is_some() {
        return Err(RocError::ResponseProtocol(
            "a decision response is still pending",
        ));
    }
    if len as usize > MAX_REQUEST_BYTES {
        return Err(RocError::RequestTooLarge);
    }
    let memory = memory(caller)?;
    let (data, host) = memory.data_and_store_mut(&mut *caller);
    let requests = admit(host, guest_slice(data, ptr, len)?)?;
    let system1 = Arc::clone(&host.system1);
    let execution = host.execution.clone();
    let limit = host.limits.response_bytes;
    let response = collect(&system1, &execution, requests, limit).await?;
    let len = u32::try_from(response.len()).map_err(|_| RocError::ResponseTooLarge(limit))?;
    caller.data_mut().pending = Some(response);
    Ok(len)
}

fn system1_response(
    mut caller: Caller<'_, Host>,
    ptr: u32,
    capacity: u32,
) -> wasmtime::Result<u32> {
    let response = caller
        .data_mut()
        .pending
        .take()
        .ok_or(RocError::ResponseProtocol(
            "no decision response is pending",
        ))?;
    if response.len() != capacity as usize {
        return Err(wasmtime::Error::new(RocError::ResponseProtocol(
            "response buffer capacity does not match the response length",
        )));
    }
    memory(&mut caller)?
        .write(&mut caller, ptr as usize, &response)
        .map_err(|_| RocError::InvalidMemoryAccess { ptr, len: capacity })?;
    Ok(capacity)
}

fn admit(
    host: &Host,
    envelope: &[u8],
) -> Result<Vec<Result<ValidatedRequest, DecideError>>, RocError> {
    let mut rest = envelope;
    let count = read_len(&mut rest)?;
    if count > MAX_BATCH_REQUESTS {
        return Err(RocError::TooManyRequests);
    }
    let mut frames = Vec::with_capacity(count);
    for _ in 0..count {
        let len = read_len(&mut rest)?;
        let (frame, tail) = rest
            .split_at_checked(len)
            .ok_or(RocError::MalformedRequest)?;
        if std::str::from_utf8(frame).is_err() {
            return Err(RocError::InvalidUtf8 {
                stream: "decision request",
            });
        }
        frames.push(frame);
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(RocError::MalformedRequest);
    }
    Ok(frames
        .into_iter()
        .map(|json| {
            host.system1
                .preflight(host.budget.get())
                .and_then(|()| host.system1.admit(&host.budget, json))
        })
        .collect())
}

fn read_len(rest: &mut &[u8]) -> Result<usize, RocError> {
    let (bytes, tail) = rest
        .split_first_chunk::<FRAME_HEADER_BYTES>()
        .ok_or(RocError::MalformedRequest)?;
    *rest = tail;
    Ok(u32::from_le_bytes(*bytes) as usize)
}

async fn decide(
    system1: &System1,
    execution: &Execution,
    request: Result<ValidatedRequest, DecideError>,
) -> Result<Result<Vec<u8>, DecideError>, RocError> {
    let request = match request {
        Ok(request) => request,
        Err(error) => return Ok(Err(error)),
    };
    execution.check()?;
    let inference = match system1.acquire().await {
        Ok(inference) => inference,
        Err(error) => return Ok(Err(error)),
    };
    execution.check()?;
    let response = inference.decide(&request).await;
    execution.check()?;
    Ok(response.and_then(|response| serde_json::to_vec(&response).map_err(DecideError::Encode)))
}

async fn collect(
    system1: &System1,
    execution: &Execution,
    requests: Vec<Result<ValidatedRequest, DecideError>>,
    limit: usize,
) -> Result<Vec<u8>, RocError> {
    let mut remaining = limit
        .checked_sub(FRAME_HEADER_BYTES)
        .ok_or(RocError::ResponseTooLarge(limit))?;
    let mut frames = vec![Vec::new(); requests.len()];
    let mut pending: FuturesUnordered<_> = requests
        .into_iter()
        .enumerate()
        .map(|(index, request)| async move { (index, decide(system1, execution, request).await) })
        .collect();
    while let Some((index, result)) = pending.next().await {
        let result = result?;
        let (status, first, second) = match &result {
            Ok(json) => (DECISION_SUCCEEDED, json.as_slice(), String::new()),
            Err(error) => (
                DECISION_FAILED,
                error.kind().as_bytes(),
                diagnostic::message(error),
            ),
        };
        let len = 1 + 2 * FRAME_HEADER_BYTES + first.len() + second.len();
        remaining = remaining
            .checked_sub(len)
            .ok_or(RocError::ResponseTooLarge(limit))?;
        let frame = &mut frames[index];
        frame.reserve_exact(len);
        frame.push(status);
        put_len(frame, first.len(), limit)?;
        frame.extend_from_slice(first);
        put_len(frame, second.len(), limit)?;
        frame.extend_from_slice(second.as_bytes());
    }
    let mut response = Vec::with_capacity(limit - remaining);
    put_len(&mut response, frames.len(), limit)?;
    for frame in frames {
        response.extend_from_slice(&frame);
    }
    Ok(response)
}

fn put_len(response: &mut Vec<u8>, len: usize, limit: usize) -> Result<(), RocError> {
    let len = u32::try_from(len).map_err(|_| RocError::ResponseTooLarge(limit))?;
    response.extend_from_slice(&len.to_le_bytes());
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
            diagnostics: String::from_utf8_lossy(&store.data().diagnostics).into_owned(),
        },
        None => RocError::Instantiate(error),
    }
}

pub(super) fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut config = Config::new();
        config.consume_fuel(true);
        Engine::new(&config).expect("Wasmtime engine configuration is valid")
    })
}

#[cfg(test)]
mod tests;
