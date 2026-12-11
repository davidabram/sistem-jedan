mod config;
mod decisions;
mod execution;
mod mcp;
mod worker;

use std::process::ExitCode;
use std::time::Duration;

use rmcp::ServiceExt;
use tokio::task::JoinError;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Config(#[from] config::Error),
    #[error("failed to build HTTP client: {0}")]
    Client(#[from] reqwest::Error),
    #[error("MCP initialization failed: {0}")]
    Initialize(String),
    #[error("MCP session failed: {0}")]
    Session(#[from] JoinError),
}

fn main() -> ExitCode {
    // Worker modes run before Tokio starts, configuration is read or credentials are loaded.
    match std::env::args_os().nth(1) {
        Some(arg) if arg == "--worker" => return worker::main(),
        Some(arg) if arg == "--sandbox-selftest" => return worker::selftest(),
        _ => {}
    }
    match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime.block_on(run()),
        Err(error) => {
            eprintln!("sistem-jedan: failed to start runtime: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> ExitCode {
    match serve().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sistem-jedan: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn serve() -> Result<(), Error> {
    let config = config::load()?;
    let timeout = Duration::from_secs(config.execution.timeout_seconds);
    let client = decisions::Client::new(config.provider, timeout)?;
    let server = mcp::Server::new(client, timeout);
    let session = server
        .clone()
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|error| Error::Initialize(error.to_string()))?
        .waiting()
        .await;
    server.drain().await;
    session?;
    Ok(())
}
