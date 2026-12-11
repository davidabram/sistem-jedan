//! The sandboxed worker side: Ibex's own NDJSON worker, run as `sistem-jedan --worker`.
//!
//! Everything here runs before any thread is spawned, so Ibex's single-threaded hardening stage
//! (closing inherited descriptors and scrubbing the environment) is sound.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ibex_agent::os_sandbox::{OsSandboxMode, run_sandbox_selftest};
use ibex_agent::tools::TaskBudget;
use ibex_agent::web_core::WebCoreProfile;
use ibex_agent::worker::{WorkerConfig, run_worker};
use ibex_agent::{AgentSandboxConfig, TurnGrantPolicy};

use crate::{config, decisions, execution};

/// Serves one execution over stdin and stdout, then exits.
pub(super) fn main() -> ExitCode {
    let config = WorkerConfig {
        sandbox_config: AgentSandboxConfig {
            max_heap_bytes: execution::MEMORY_LIMIT,
            fuel_budget: execution::FUEL_BUDGET,
            // The parent sends the remaining deadline with the run and enforces it itself.
            timeout: Some(Duration::from_secs(config::MAX_TIMEOUT_SECONDS)),
            initial_now_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or(i64::MAX)),
            seed: RandomState::new().build_hasher().finish(),
            enable_virtual_timers: false,
            is_typescript: true,
            web_core: WebCoreProfile::default(),
            prelude_ibcs: Vec::new(),
            max_in_flight: decisions::MAX_CALLS as usize,
            grant_policy: TurnGrantPolicy::Only([execution::DECIDE.to_owned()].into()),
            max_inline_result_bytes: execution::MAX_RESULT_BYTES,
            hardened_va_cage: true,
            ..AgentSandboxConfig::default()
        },
        task_budget: Arc::new(TaskBudget::new(
            execution::FUEL_BUDGET,
            decisions::MAX_CALLS,
        )),
        max_frame_bytes: execution::MAX_FRAME_BYTES,
        os_sandbox: OsSandboxMode::Strict,
        fuel_ceiling: execution::FUEL_BUDGET,
        timeout_ceiling: Duration::from_secs(config::MAX_TIMEOUT_SECONDS),
        abort_on_stdin_eof: true,
    };
    match run_worker(config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sistem-jedan worker: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Runs Ibex's strict OS sandbox self-test in this process and reports the result.
pub(super) fn selftest() -> ExitCode {
    match run_sandbox_selftest(OsSandboxMode::Strict) {
        Ok(level) => {
            println!("ok: strict OS sandbox active ({})", level.as_str());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("sistem-jedan selftest: {error}");
            ExitCode::FAILURE
        }
    }
}
