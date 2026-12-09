mod config;
mod decisions;
mod js;
mod logic;
mod mcp;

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

#[tokio::main]
async fn main() -> ExitCode {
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
    mcp::Server::new(client, timeout)
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|error| Error::Initialize(error.to_string()))?
        .waiting()
        .await?;
    Ok(())
}
