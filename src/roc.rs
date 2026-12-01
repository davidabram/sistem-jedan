use std::sync::Arc;
use std::task::ready;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio_util::sync::CancellationToken;
use wasmtime::{
    Caller, Config, Engine, ExternType, FuncType, InstancePre, Linker, Memory, Module,
    ResourceLimiter, Store, Trap, TypedFunc, ValType,
};

use crate::config::BYTES_PER_MIB;
use crate::cpu::Throttle;
use crate::decisions::ValidatedRequest;
use crate::diagnostic;
use crate::system1::{Budget, DecideError, System1};

const INTERPRETER: &[u8] = include_bytes!(env!(
    "ROC_SYSTEM1_WASM",
    "ROC_SYSTEM1_WASM must name the Nix-built roc-system1.wasm; build with `nix build` or inside `nix develop`"
));

pub(super) const MAX_SOURCE_BYTES: usize = 64 * 1024;
pub(super) const MAX_OUTPUT_BYTES: usize = BYTES_PER_MIB;
pub(super) const MAX_RESPONSE_BYTES: usize = 16 * BYTES_PER_MIB;
pub(super) const MAX_BATCH_REQUESTS: usize = 256;
pub(super) const FUEL_PER_SECOND: u64 = 30_000_000_000;
pub(super) const TIMEOUT_KIND: &str = "timeout";
pub(super) const OUT_OF_MEMORY_KIND: &str = "out_of_memory";
pub(super) const ENGINE_KIND: &str = "engine";
const MAX_REQUEST_BYTES: usize = 16 * BYTES_PER_MIB;
const MAX_DIAGNOSTIC_BYTES: usize = 64 * 1024;
const YIELD_FUEL: u64 = 1_000_000;
const OUTPUT_ACCEPTED: u32 = 0;
const OUTPUT_NOT_JSON: u32 = 1;
const OUTPUT_TOO_LARGE: u32 = 2;
const MAIN_FAILED: u32 = 1;
const RUNTIME_ERROR: u32 = 253;
const ARENA_EXHAUSTED: u32 = 254;
const COMPILATION_FAILED: u32 = 255;
const DECISION_FAILED: u8 = 0;
const DECISION_SUCCEEDED: u8 = 1;
const FRAME_HEADER_BYTES: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Signature {
    Write,
    Call,
}

const IMPORTS: [(&str, Signature); 4] = [
    ("diagnostic_write", Signature::Write),
    ("output_write", Signature::Call),
    ("system1_request", Signature::Call),
    ("system1_response", Signature::Call),
];

#[derive(Debug, thiserror::Error)]
pub(super) enum RocError {
    #[error("Roc source is {0} bytes, more than the {MAX_SOURCE_BYTES} byte limit")]
    SourceTooLarge(usize),
    #[error("Roc compilation failed:\n{0}")]
    Compile(String),
    #[error("{0}")]
    Runtime(String),
    #[error("the Roc program exceeded the {} MiB memory limit{}", .limit / BYTES_PER_MIB, details(.diagnostics))]
    OutOfMemory { limit: usize, diagnostics: String },
    #[error("the Roc compiler exhausted its fixed working memory; split or simplify the program")]
    ArenaExhausted,
    #[error("the Roc program used all {0} units of fuel")]
    FuelExhausted(u64),
    #[error("execution exceeded the {}ms deadline", .0.as_millis())]
    Timeout(Duration),
    #[error("execution cancelled")]
    Cancelled,
    #[error("no final output; call Output.write! with a JSON string exactly once")]
    MissingOutput,
    #[error("Output.write! rejected the final output because it is not valid JSON")]
    OutputNotJson,
    #[error("Output.write! accepted a final result more than once")]
    MultipleOutputs,
    #[error(
        "the final output exceeds the {MAX_OUTPUT_BYTES} byte limit; filter or aggregate results before writing them"
    )]
    OutputTooLarge,
    #[error("decision responses exceed the {0} byte limit for one System1 call")]
    ResponseTooLarge(usize),
    #[error("a decision batch may contain at most {MAX_BATCH_REQUESTS} requests")]
    TooManyRequests,
    #[error("a decision batch exceeds the {MAX_REQUEST_BYTES} byte limit")]
    RequestTooLarge,
    #[error(
        "execution.memory_limit_mb is {} MiB, but the embedded Roc interpreter needs at least {required_mib} MiB of linear memory; set execution.memory_limit_mb to {required_mib} or more",
        .limit / BYTES_PER_MIB,
        required_mib = .required.div_ceil(BYTES_PER_MIB)
    )]
    MemoryLimit { limit: usize, required: usize },
    #[error("failed to configure Wasmtime: {0}")]
    Engine(wasmtime::Error),
    #[error("failed to compile the Roc interpreter: {0}")]
    Load(wasmtime::Error),
    #[error("failed to instantiate the Roc interpreter: {0}")]
    Instantiate(wasmtime::Error),
    #[error("the Roc interpreter failed: {0}")]
    Host(wasmtime::Error),
    #[error("the interpreter could not allocate {0} bytes of guest memory")]
    GuestAllocation(usize),
    #[error("guest memory access at {ptr} with length {len} is out of bounds")]
    InvalidMemoryAccess { ptr: u32, len: u32 },
    #[error("{stream} is not valid UTF-8")]
    InvalidUtf8 { stream: &'static str },
    #[error("unexpected {kind} {name}")]
    UnexpectedInterface { kind: &'static str, name: String },
    #[error("decision request envelope is malformed")]
    MalformedRequest,
    #[error("decision response protocol violated: {0}")]
    ResponseProtocol(&'static str),
}

impl RocError {
    #[must_use]
    pub(super) const fn kind(&self) -> &'static str {
        match self {
            Self::SourceTooLarge(_) => "source_too_large",
            Self::Compile(_) => "compile_error",
            Self::Runtime(_) => "runtime_error",
            Self::OutOfMemory { .. } | Self::ArenaExhausted => OUT_OF_MEMORY_KIND,
            Self::FuelExhausted(_) => "fuel_exhausted",
            Self::Timeout(_) => TIMEOUT_KIND,
            Self::Cancelled => "cancelled",
            Self::MissingOutput => "missing_output",
            Self::OutputNotJson | Self::MultipleOutputs => "invalid_output",
            Self::OutputTooLarge => "result_too_large",
            Self::ResponseTooLarge(_) => "response_too_large",
            Self::TooManyRequests | Self::RequestTooLarge => "batch_too_large",
            Self::MemoryLimit { .. }
            | Self::Engine(_)
            | Self::Load(_)
            | Self::Instantiate(_)
            | Self::Host(_)
            | Self::GuestAllocation(_)
            | Self::InvalidMemoryAccess { .. }
            | Self::InvalidUtf8 { .. }
            | Self::UnexpectedInterface { .. }
            | Self::MalformedRequest
            | Self::ResponseProtocol(_) => ENGINE_KIND,
        }
    }
}

fn details(diagnostics: &str) -> String {
    if diagnostics.is_empty() {
        String::new()
    } else {
        format!(":\n{diagnostics}")
    }
}

#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub(super) timeout: Duration,
    pub(super) memory_bytes: usize,
    pub(super) vcpu_per_execution: Option<f64>,
    pub(super) fuel: u64,
    pub(super) response_bytes: usize,
}

impl Limits {
    #[must_use]
    pub(super) const fn new(
        timeout: Duration,
        memory_bytes: usize,
        vcpu_per_execution: Option<f64>,
    ) -> Self {
        Self {
            timeout,
            memory_bytes,
            vcpu_per_execution,
            fuel: timeout.as_secs().saturating_mul(FUEL_PER_SECOND),
            response_bytes: MAX_RESPONSE_BYTES,
        }
    }
}

#[derive(Clone)]
struct Execution {
    deadline: Instant,
    timeout: Duration,
    cancellation: CancellationToken,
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

pub(super) struct Host {
    memory_bytes: usize,
    memory_exhausted: bool,
    response_bytes: usize,
    execution: Execution,
    system1: Arc<System1>,
    budget: Budget,
    pending: Option<Vec<u8>>,
    output: Option<serde_json::Value>,
    rejected: Option<RocError>,
    diagnostics: Vec<u8>,
}

impl Host {
    fn out_of_memory(&self) -> RocError {
        RocError::OutOfMemory {
            limit: self.memory_bytes,
            diagnostics: String::from_utf8_lossy(&self.diagnostics).trim().to_owned(),
        }
    }

    fn finish(self, exit_code: u32) -> Result<serde_json::Value, RocError> {
        let diagnostics = String::from_utf8_lossy(&self.diagnostics).trim().to_owned();
        match (exit_code, self.output, self.rejected) {
            (0, Some(output), _) => Ok(output),
            (0 | MAIN_FAILED, None, Some(rejected)) => Err(rejected),
            (0, None, None) => Err(RocError::MissingOutput),
            _ if self.memory_exhausted => Err(RocError::OutOfMemory {
                limit: self.memory_bytes,
                diagnostics,
            }),
            (MAIN_FAILED, ..) => Err(RocError::Runtime(diagnostics)),
            (RUNTIME_ERROR, ..) => Err(RocError::Runtime(format!(
                "Roc runtime error{}",
                details(&diagnostics)
            ))),
            (ARENA_EXHAUSTED, ..) => Err(RocError::ArenaExhausted),
            (COMPILATION_FAILED, ..) => Err(RocError::Compile(diagnostics)),
            (exit_code, ..) => Err(RocError::UnexpectedInterface {
                kind: "exit code",
                name: exit_code.to_string(),
            }),
        }
    }
}

impl ResourceLimiter for Host {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if maximum.is_some_and(|maximum| desired > maximum) {
            return Ok(false);
        }
        let allowed = desired <= self.memory_bytes;
        self.memory_exhausted |= !allowed;
        Ok(allowed)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(maximum.is_none_or(|maximum| desired <= maximum))
    }

    fn instances(&self) -> usize {
        1
    }

    fn tables(&self) -> usize {
        1
    }

    fn memories(&self) -> usize {
        1
    }
}

#[derive(Debug)]
pub(super) struct Output {
    pub(super) result: serde_json::Value,
    pub(super) fuel_consumed: u64,
    pub(super) memory_bytes: usize,
}

#[derive(Clone)]
pub(super) struct Interpreter {
    pre: InstancePre<Host>,
    minimum_memory_bytes: usize,
}

impl Interpreter {
    pub(super) fn load() -> Result<Self, RocError> {
        let interpreter = Self::new(&engine()?, INTERPRETER);
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        unsafe {
            libc::malloc_trim(0);
        }
        interpreter
    }

    fn new(engine: &Engine, wasm: &[u8]) -> Result<Self, RocError> {
        let module = Module::new(engine, wasm).map_err(RocError::Load)?;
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
        let minimum_memory_bytes = match module.get_export("memory") {
            Some(ExternType::Memory(memory)) => memory
                .minimum()
                .checked_mul(memory.page_size())
                .and_then(|bytes| usize::try_from(bytes).ok()),
            _ => None,
        }
        .ok_or_else(|| RocError::UnexpectedInterface {
            kind: "export",
            name: "memory".to_owned(),
        })?;
        let mut linker = Linker::new(engine);
        link(&mut linker).map_err(RocError::Instantiate)?;
        let pre = linker
            .instantiate_pre(&module)
            .map_err(RocError::Instantiate)?;
        Ok(Self {
            pre,
            minimum_memory_bytes,
        })
    }

    #[must_use]
    pub(super) const fn minimum_memory_bytes(&self) -> usize {
        self.minimum_memory_bytes
    }

    pub(super) fn check(&self, limits: &Limits) -> Result<(), RocError> {
        if limits.memory_bytes < self.minimum_memory_bytes {
            return Err(RocError::MemoryLimit {
                limit: limits.memory_bytes,
                required: self.minimum_memory_bytes,
            });
        }
        Ok(())
    }

    fn store(
        &self,
        limits: Limits,
        system1: Arc<System1>,
        cancellation: CancellationToken,
        deadline: Instant,
    ) -> Result<Store<Host>, RocError> {
        let mut store = Store::new(
            self.pre.module().engine(),
            Host {
                memory_bytes: limits.memory_bytes,
                memory_exhausted: false,
                response_bytes: limits.response_bytes,
                execution: Execution {
                    deadline,
                    timeout: limits.timeout,
                    cancellation,
                },
                budget: system1.budget(),
                system1,
                pending: None,
                output: None,
                rejected: None,
                diagnostics: Vec::new(),
            },
        );
        store.limiter(|host| host);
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
        let mut work =
            std::pin::pin!(self.execute(source, limits, system1, cancellation.clone(), deadline));
        let mut throttle = limits.vcpu_per_execution.map(Throttle::new);
        let mut pause = std::pin::pin!(tokio::time::sleep(Duration::ZERO));
        let mut paused = false;
        let throttled = std::future::poll_fn(|cx| {
            if let Some(throttle) = &mut throttle {
                if !paused && let Some(duration) = throttle.pace(deadline) {
                    pause.as_mut().reset((Instant::now() + duration).into());
                    paused = true;
                }
                if paused {
                    ready!(pause.as_mut().poll(cx));
                    paused = false;
                }
            }
            work.as_mut().poll(cx)
        });
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(RocError::Cancelled),
            result = tokio::time::timeout_at(deadline.into(), throttled) => {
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
            .map_err(|error| {
                if store.data().memory_exhausted {
                    store.data().out_of_memory()
                } else {
                    RocError::Instantiate(error)
                }
            })?;
        let memory =
            instance
                .get_memory(&mut store, "memory")
                .ok_or(RocError::UnexpectedInterface {
                    kind: "export",
                    name: "memory".to_owned(),
                })?;
        let init: TypedFunc<(), ()> = typed(&instance, &mut store, "init")?;
        let allocate_buffer: TypedFunc<u32, u32> = typed(&instance, &mut store, "allocateBuffer")?;
        let compile_and_run: TypedFunc<(u32, u32), u32> =
            typed(&instance, &mut store, "compileAndRun")?;
        init.call_async(&mut store, ())
            .await
            .map_err(|error| fault(error, &store, limits.fuel))?;
        let len =
            u32::try_from(source.len()).map_err(|_| RocError::SourceTooLarge(source.len()))?;
        let ptr = allocate_buffer
            .call_async(&mut store, len)
            .await
            .map_err(|error| fault(error, &store, limits.fuel))?;
        if ptr == 0 {
            return Err(RocError::GuestAllocation(source.len()));
        }
        memory
            .write(&mut store, ptr as usize, source.as_bytes())
            .map_err(|_| RocError::InvalidMemoryAccess { ptr, len })?;
        let exit_code = compile_and_run
            .call_async(&mut store, (ptr, len))
            .await
            .map_err(|error| fault(error, &store, limits.fuel))?;
        let fuel_consumed = limits.fuel - store.get_fuel().map_err(RocError::Host)?;
        let memory_bytes = memory.data_size(&store);
        let host = store.into_data();
        host.execution.check()?;
        Ok(Output {
            result: host.finish(exit_code)?,
            fuel_consumed,
            memory_bytes,
        })
    }
}

fn link(linker: &mut Linker<Host>) -> wasmtime::Result<()> {
    linker.func_wrap("env", "diagnostic_write", diagnostic_write)?;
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

fn diagnostic_write(mut caller: Caller<'_, Host>, ptr: u32, len: u32) -> wasmtime::Result<()> {
    let memory = memory(&mut caller)?;
    let (data, host) = memory.data_and_store_mut(&mut caller);
    let bytes = guest_slice(data, ptr, len)?;
    let available = MAX_DIAGNOSTIC_BYTES - host.diagnostics.len();
    host.diagnostics
        .extend_from_slice(&bytes[..bytes.len().min(available)]);
    Ok(())
}

fn output_write(mut caller: Caller<'_, Host>, ptr: u32, len: u32) -> wasmtime::Result<u32> {
    if caller.data().output.is_some() {
        return Err(wasmtime::Error::new(RocError::MultipleOutputs));
    }
    let memory = memory(&mut caller)?;
    let (data, host) = memory.data_and_store_mut(&mut caller);
    let bytes = guest_slice(data, ptr, len)?;
    if bytes.len() > MAX_OUTPUT_BYTES {
        host.rejected = Some(RocError::OutputTooLarge);
        return Ok(OUTPUT_TOO_LARGE);
    }
    if let Ok(value) = serde_json::from_slice(bytes) {
        host.output = Some(value);
        Ok(OUTPUT_ACCEPTED)
    } else {
        host.rejected = Some(RocError::OutputNotJson);
        Ok(OUTPUT_NOT_JSON)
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
    let limit = host.response_bytes;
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
    host: &mut Host,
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
        .map(|json| host.system1.admit(&mut host.budget, json))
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

fn fault(error: wasmtime::Error, store: &Store<Host>, fuel: u64) -> RocError {
    let error = match error.downcast::<RocError>() {
        Ok(error) => return error,
        Err(error) => error,
    };
    let host = store.data();
    match error.downcast_ref::<Trap>() {
        Some(Trap::OutOfFuel) => RocError::FuelExhausted(fuel),
        _ if host.memory_exhausted => host.out_of_memory(),
        Some(trap) => RocError::Runtime(format!(
            "the Roc program crashed ({trap}){}",
            details(String::from_utf8_lossy(&host.diagnostics).trim())
        )),
        None => RocError::Host(error),
    }
}

fn engine() -> Result<Engine, RocError> {
    let mut config = Config::new();
    config.consume_fuel(true);
    Engine::new(&config).map_err(RocError::Engine)
}

#[cfg(test)]
mod tests;
