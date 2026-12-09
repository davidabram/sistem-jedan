use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rquickjs::function::Async;
use rquickjs::{
    AsyncContext, AsyncRuntime, CaughtError, Ctx, Exception, Function, Object, Promise, Value,
};
use tokio_util::sync::CancellationToken;

use crate::decisions::{self, Client, Request};
use crate::logic;

pub(super) const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
pub(super) const MAX_RESULT_BYTES: usize = 1024 * 1024;
const STACK_LIMIT: usize = 512 * 1024;
const MAX_MESSAGE_BYTES: usize = 8 * 1024;
const DECIDE: &str = "system1.decide";
const EVALUATE: &str = "logic.evaluate";

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("execution exceeded the {}ms deadline", .0.as_millis())]
    Timeout(Duration),
    #[error("execution cancelled")]
    Cancelled,
    #[error("{0}")]
    Exception(String),
    #[error("no value returned; use an explicit top-level `return`")]
    MissingReturn,
    #[error("result is not JSON-serializable: {0}")]
    Unserializable(String),
    #[error("serialized result exceeds {MAX_RESULT_BYTES} bytes")]
    ResultTooLarge,
    #[error("JavaScript engine error: {0}")]
    Engine(#[from] rquickjs::Error),
}

pub(super) async fn run(
    code: &str,
    timeout: Duration,
    client: Arc<Client>,
    cancellation: CancellationToken,
) -> Result<serde_json::Value, Error> {
    let deadline = Instant::now() + timeout;
    let runtime = AsyncRuntime::new()?;
    runtime.set_memory_limit(MEMORY_LIMIT).await;
    runtime.set_max_stack_size(STACK_LIMIT).await;
    let interrupted = cancellation.clone();
    runtime
        .set_interrupt_handler(Some(Box::new(move || {
            Instant::now() >= deadline || interrupted.is_cancelled()
        })))
        .await;
    let context = AsyncContext::full(&runtime).await?;
    let source = format!("(async () => {{\n{code}\n}})()");
    let work = context.async_with(async |ctx| {
        install(&ctx, client).map_err(|error| exception(&ctx, error))?;
        let promise: Promise = ctx.eval(source).map_err(|error| exception(&ctx, error))?;
        let value: Value = promise
            .into_future()
            .await
            .map_err(|error| exception(&ctx, error))?;
        to_json(&ctx, value)
    });
    let result = tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(Error::Cancelled),
        result = tokio::time::timeout_at(deadline.into(), work) => {
            result.unwrap_or(Err(Error::Timeout(timeout)))
        }
    };
    if cancellation.is_cancelled() {
        Err(Error::Cancelled)
    } else if Instant::now() >= deadline {
        Err(Error::Timeout(timeout))
    } else {
        result
    }
}

fn install<'js>(ctx: &Ctx<'js>, client: Arc<Client>) -> rquickjs::Result<()> {
    let calls = Cell::new(0);
    let decide = Function::new(
        ctx.clone(),
        Async(move |ctx: Ctx<'js>, input: Value<'js>| {
            let request = prepare(&ctx, input, &calls);
            let client = Arc::clone(&client);
            async move {
                let response = match request {
                    Ok(request) => client.decide(&request).await,
                    Err(error) => Err(error),
                }
                .map_err(|error| throw(&ctx, DECIDE, &error))?;
                let json = serde_json::to_string(&response)
                    .map_err(|error| throw(&ctx, DECIDE, &error))?;
                ctx.json_parse(json)
            }
        }),
    )?
    .with_name("decide")?;
    let system1 = Object::new(ctx.clone())?;
    system1.set("decide", decide)?;
    ctx.globals().set("system1", system1)?;

    let evaluate = Function::new(ctx.clone(), |ctx: Ctx<'js>, input: Value<'js>| {
        let json = evaluate(&ctx, input).map_err(|error| throw(&ctx, EVALUATE, &error))?;
        ctx.json_parse(json)
    })?
    .with_name("evaluate")?;
    let logic = Object::new(ctx.clone())?;
    logic.set("evaluate", evaluate)?;
    ctx.globals().set("logic", logic)
}

fn evaluate<'js>(ctx: &Ctx<'js>, input: Value<'js>) -> Result<String, logic::Error> {
    let json = stringify(ctx, input).ok_or(logic::Error::Unserializable)?;
    if json.len() > logic::MAX_INPUT_BYTES {
        return Err(logic::Error::InputTooLarge);
    }
    let relations = logic::evaluate(&logic::Request::parse(&json)?)?;
    let json = serde_json::to_string(&relations).map_err(|_| logic::Error::Unserializable)?;
    if json.len() > MAX_RESULT_BYTES {
        return Err(logic::Error::ResultTooLarge);
    }
    Ok(json)
}

fn prepare<'js>(
    ctx: &Ctx<'js>,
    input: Value<'js>,
    calls: &Cell<u32>,
) -> Result<Request, decisions::Error> {
    if calls.get() >= decisions::MAX_CALLS {
        return Err(decisions::Error::CallLimit);
    }
    calls.set(calls.get() + 1);
    let json = stringify(ctx, input).ok_or(decisions::Error::Unserializable)?;
    if json.len() > decisions::MAX_INPUT_BYTES {
        return Err(decisions::Error::InputTooLarge);
    }
    Request::parse(&json)
}

fn stringify<'js>(ctx: &Ctx<'js>, input: Value<'js>) -> Option<String> {
    let json = ctx
        .json_stringify(input)
        .ok()
        .flatten()
        .and_then(|json| json.to_string().ok());
    if json.is_none() {
        ctx.catch();
    }
    json
}

fn throw(ctx: &Ctx<'_>, api: &str, error: &impl std::fmt::Display) -> rquickjs::Error {
    Exception::throw_message(ctx, &truncate(format!("{api}: {error}")))
}

fn to_json<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<serde_json::Value, Error> {
    if value.is_undefined() {
        return Err(Error::MissingReturn);
    }
    let type_name = value.type_name();
    let json = ctx
        .json_stringify(value)
        .map_err(|error| match exception(ctx, error) {
            Error::Exception(message) => Error::Unserializable(message),
            error => error,
        })?
        .ok_or_else(|| Error::Unserializable(type_name.to_owned()))?
        .to_string()?;
    if json.len() > MAX_RESULT_BYTES {
        return Err(Error::ResultTooLarge);
    }
    serde_json::from_str(&json).map_err(|error| Error::Unserializable(error.to_string()))
}

fn exception(ctx: &Ctx<'_>, error: rquickjs::Error) -> Error {
    let message = match CaughtError::from_error(ctx, error) {
        CaughtError::Error(error) => return Error::Engine(error),
        CaughtError::Exception(exception) => {
            let name: String = exception.get("name").unwrap_or_else(|_| "Error".to_owned());
            let message = exception.message().unwrap_or_default();
            match exception.stack() {
                Some(stack) => format!("{name}: {message}\n{stack}"),
                None => format!("{name}: {message}"),
            }
        }
        CaughtError::Value(value) => {
            let type_name = value.type_name();
            let json = ctx
                .json_stringify(value)
                .ok()
                .flatten()
                .and_then(|json| json.to_string().ok());
            format!("Uncaught {}", json.as_deref().unwrap_or(type_name))
        }
    };
    ctx.catch();
    Error::Exception(truncate(message))
}

fn truncate(mut message: String) -> String {
    if message.len() > MAX_MESSAGE_BYTES {
        message.truncate(message.floor_char_boundary(MAX_MESSAGE_BYTES));
        message.push_str("… [truncated]");
    }
    message
}
