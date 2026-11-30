use std::cell::Cell;
use std::num::{NonZeroU32, NonZeroUsize};

use tokio::sync::Semaphore;

use crate::config::BYTES_PER_MIB;
use crate::decisions::{self, DecisionsError, RequestError, Response, ValidatedRequest};

pub(super) const INVALID_INPUT_KIND: &str = "invalid_input";
pub(super) const CALL_LIMIT_KIND: &str = "call_limit_exceeded";
pub(super) const INPUT_BUDGET_KIND: &str = "input_budget_exceeded";
pub(super) const PROVIDER_NOT_CONFIGURED_KIND: &str = "provider_not_configured";
pub(super) const MAX_DECISION_INPUT_BYTES: usize = BYTES_PER_MIB;

pub(super) struct System1 {
    client: Option<decisions::Client>,
    permits: Semaphore,
    max_calls: NonZeroU32,
    max_input_bytes: NonZeroUsize,
}

/// Remaining decision calls and input bytes of one execution.
#[derive(Clone, Copy)]
pub(super) struct Budget {
    calls: u32,
    input_bytes: usize,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum DecideError {
    #[error("system1.decide() is unavailable because no [provider] is configured")]
    ProviderNotConfigured,
    #[error("system1.decide() may be called at most {0} times per execution")]
    CallLimitExceeded(NonZeroU32),
    #[error("decision input is not JSON-serializable: {0}")]
    Unserializable(String),
    #[error("serialized decision input exceeds the {MAX_DECISION_INPUT_BYTES} byte limit")]
    InputTooLarge,
    #[error("system1.decide() may admit at most {0} bytes of serialized input per execution")]
    InputBudgetExceeded(NonZeroUsize),
    #[error("invalid decision input: {0}")]
    InvalidInput(#[from] RequestError),
    #[error(transparent)]
    Decisions(DecisionsError),
    #[error("failed to encode the decision response: {0}")]
    Encode(#[source] serde_json::Error),
    #[error("the inference request limiter is closed")]
    LimiterClosed,
}

impl DecideError {
    pub(super) fn kind(&self) -> &'static str {
        match self {
            Self::ProviderNotConfigured => PROVIDER_NOT_CONFIGURED_KIND,
            Self::CallLimitExceeded(_) => CALL_LIMIT_KIND,
            Self::InputBudgetExceeded(_) => INPUT_BUDGET_KIND,
            Self::Unserializable(_) | Self::InputTooLarge | Self::InvalidInput(_) => {
                INVALID_INPUT_KIND
            }
            Self::Decisions(error) => error.kind(),
            Self::Encode(_) => "encode",
            Self::LimiterClosed => decisions::TRANSPORT_KIND,
        }
    }
}

impl System1 {
    #[must_use]
    pub(super) fn new(
        client: Option<decisions::Client>,
        max_concurrent_requests: usize,
        max_calls: NonZeroU32,
        max_input_bytes: NonZeroUsize,
    ) -> Self {
        Self {
            client,
            permits: Semaphore::new(max_concurrent_requests),
            max_calls,
            max_input_bytes,
        }
    }

    /// Returns the full budget for a new execution.
    #[must_use]
    pub(super) fn budget(&self) -> Budget {
        Budget {
            calls: self.max_calls.get(),
            input_bytes: self.max_input_bytes.get(),
        }
    }

    /// Rejects a decision before its input is serialized.
    ///
    /// Serialization may run user code that spends the budget, so
    /// [`System1::admit`] checks it again.
    pub(super) fn preflight(&self, budget: Budget) -> Result<(), DecideError> {
        if self.client.is_none() {
            return Err(DecideError::ProviderNotConfigured);
        }
        if budget.calls == 0 {
            return Err(DecideError::CallLimitExceeded(self.max_calls));
        }
        if budget.input_bytes == 0 {
            return Err(DecideError::InputBudgetExceeded(self.max_input_bytes));
        }
        Ok(())
    }

    /// Charges serialized input to the budget, then validates it.
    ///
    /// Admitted input bytes are never refunded. A call is charged only once
    /// the input validates.
    pub(super) fn admit(
        &self,
        budget: &Cell<Budget>,
        json: &[u8],
    ) -> Result<ValidatedRequest, DecideError> {
        if json.len() > MAX_DECISION_INPUT_BYTES {
            return Err(DecideError::InputTooLarge);
        }
        let current = budget.get();
        if current.calls == 0 {
            return Err(DecideError::CallLimitExceeded(self.max_calls));
        }
        let input_bytes = current
            .input_bytes
            .checked_sub(json.len())
            .ok_or(DecideError::InputBudgetExceeded(self.max_input_bytes))?;
        budget.set(Budget {
            input_bytes,
            ..current
        });
        let request = ValidatedRequest::from_json(json)?;
        let current = budget.get();
        let calls = current
            .calls
            .checked_sub(1)
            .ok_or(DecideError::CallLimitExceeded(self.max_calls))?;
        budget.set(Budget { calls, ..current });
        Ok(request)
    }

    /// Sends an admitted request to the provider under the global inference
    /// limit.
    ///
    /// `check` runs after an inference permit is acquired and again after the
    /// provider responds. Its error is returned in the outer result.
    pub(super) async fn decide<E>(
        &self,
        request: &ValidatedRequest,
        check: impl Fn() -> Result<(), E>,
    ) -> Result<Result<Response, DecideError>, E> {
        let Some(client) = self.client.as_ref() else {
            return Ok(Err(DecideError::ProviderNotConfigured));
        };
        let Ok(permit) = self.permits.acquire().await else {
            return Ok(Err(DecideError::LimiterClosed));
        };
        check()?;
        let response = match client.decide(request).await {
            Ok(response) => response,
            Err(error) => return Ok(Err(DecideError::Decisions(error))),
        };
        drop(permit);
        check()?;
        Ok(Ok(response))
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::config;

    const VALID: &[u8] = br#"{"state":"s","questions":{"q":{"type":"noul","instructions":"i"}}}"#;
    const INVALID: &[u8] = br#"{"state":"s","questions":{}}"#;

    fn system1(client: Option<decisions::Client>, calls: u32, input_bytes: usize) -> System1 {
        System1::new(
            client,
            1,
            NonZeroU32::new(calls).unwrap(),
            NonZeroUsize::new(input_bytes).unwrap(),
        )
    }

    fn client(endpoint: &str) -> decisions::Client {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "sistem-jedan-system1-{}-{}.toml",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(
            &path,
            format!(
                "[provider]\nendpoint = \"{endpoint}\"\nmodel = \"m\"\napi_key = \"k\"\n\n[execution]\ntimeout_seconds = 5\n"
            ),
        )
        .unwrap();
        let loaded = config::load(["--config".into(), path.clone().into_os_string()]);
        std::fs::remove_file(&path).unwrap();
        let file = loaded.unwrap().file.unwrap();
        decisions::Client::new(file.provider, Duration::from_secs(5)).unwrap()
    }

    fn remaining(budget: &Cell<Budget>) -> (u32, usize) {
        (budget.get().calls, budget.get().input_bytes)
    }

    #[test]
    fn valid_request_consumes_input_bytes_and_call() {
        let system1 = system1(None, 2, 1000);
        let budget = Cell::new(system1.budget());
        system1.admit(&budget, VALID).unwrap();
        assert_eq!(remaining(&budget), (1, 1000 - VALID.len()));
    }

    #[test]
    fn invalid_request_consumes_input_bytes_only() {
        let system1 = system1(None, 2, 1000);
        let budget = Cell::new(system1.budget());
        let error = system1.admit(&budget, INVALID).err().unwrap();
        assert_eq!(error.kind(), INVALID_INPUT_KIND);
        assert!(matches!(error, DecideError::InvalidInput(_)));
        assert_eq!(remaining(&budget), (2, 1000 - INVALID.len()));
    }

    #[test]
    fn oversized_request_consumes_nothing() {
        let system1 = system1(None, 2, 2 * MAX_DECISION_INPUT_BYTES);
        let budget = Cell::new(system1.budget());
        let json = vec![b' '; MAX_DECISION_INPUT_BYTES + 1];
        let error = system1.admit(&budget, &json).err().unwrap();
        assert!(matches!(error, DecideError::InputTooLarge));
        assert_eq!(remaining(&budget), (2, 2 * MAX_DECISION_INPUT_BYTES));
        let system1 = self::system1(None, 2, VALID.len() - 1);
        let budget = Cell::new(system1.budget());
        let error = system1.admit(&budget, VALID).err().unwrap();
        assert!(matches!(error, DecideError::InputBudgetExceeded(_)));
        assert_eq!(remaining(&budget), (2, VALID.len() - 1));
    }

    #[test]
    fn exhausted_budgets_reject_requests() {
        let system1 = system1(Some(client("https://127.0.0.1:1/")), 1, 1000);
        let budget = Cell::new(system1.budget());
        system1.admit(&budget, VALID).unwrap();
        assert!(matches!(
            system1.preflight(budget.get()),
            Err(DecideError::CallLimitExceeded(_))
        ));
        assert!(matches!(
            system1.admit(&budget, VALID),
            Err(DecideError::CallLimitExceeded(_))
        ));
        assert_eq!(remaining(&budget), (0, 1000 - VALID.len()));
        let system1 = self::system1(Some(client("https://127.0.0.1:1/")), 5, INVALID.len());
        let budget = Cell::new(system1.budget());
        assert!(system1.admit(&budget, INVALID).is_err());
        assert!(matches!(
            system1.preflight(budget.get()),
            Err(DecideError::InputBudgetExceeded(_))
        ));
        assert!(matches!(
            system1.admit(&budget, INVALID),
            Err(DecideError::InputBudgetExceeded(_))
        ));
        assert_eq!(remaining(&budget), (5, 0));
    }

    #[test]
    fn stale_preflight_cannot_bypass_budgets() {
        let system1 = system1(Some(client("https://127.0.0.1:1/")), 1, 1000);
        let budget = Cell::new(system1.budget());
        system1.preflight(budget.get()).unwrap();
        system1.preflight(budget.get()).unwrap();
        system1.admit(&budget, VALID).unwrap();
        assert!(matches!(
            system1.admit(&budget, VALID),
            Err(DecideError::CallLimitExceeded(_))
        ));
        let system1 = self::system1(Some(client("https://127.0.0.1:1/")), 5, VALID.len() + 1);
        let budget = Cell::new(system1.budget());
        system1.preflight(budget.get()).unwrap();
        system1.preflight(budget.get()).unwrap();
        system1.admit(&budget, VALID).unwrap();
        assert!(matches!(
            system1.admit(&budget, VALID),
            Err(DecideError::InputBudgetExceeded(_))
        ));
        assert_eq!(remaining(&budget), (4, 1));
    }

    #[test]
    fn missing_provider_takes_precedence() {
        let system1 = system1(None, 1, VALID.len());
        let budget = Cell::new(system1.budget());
        let error = system1.preflight(budget.get()).err().unwrap();
        assert!(matches!(error, DecideError::ProviderNotConfigured));
        assert_eq!(error.kind(), PROVIDER_NOT_CONFIGURED_KIND);
        system1.admit(&budget, VALID).unwrap();
        assert!(matches!(
            system1.preflight(budget.get()),
            Err(DecideError::ProviderNotConfigured)
        ));
    }

    #[tokio::test]
    async fn missing_provider_rejects_decide() {
        let system1 = system1(None, 1, 1000);
        let budget = Cell::new(system1.budget());
        let request = system1.admit(&budget, VALID).unwrap();
        let result = system1.decide(&request, || Ok::<_, ()>(())).await;
        assert!(matches!(
            result,
            Ok(Err(DecideError::ProviderNotConfigured))
        ));
    }

    #[test]
    fn executions_receive_independent_budgets() {
        let system1 = system1(None, 1, 1000);
        let first = Cell::new(system1.budget());
        system1.admit(&first, VALID).unwrap();
        assert!(system1.admit(&first, VALID).is_err());
        let second = Cell::new(system1.budget());
        assert_eq!(remaining(&second), (1, 1000));
        system1.admit(&second, VALID).unwrap();
    }

    #[tokio::test]
    async fn cancellation_while_waiting_for_permit_prevents_dispatch() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("https://{}/", listener.local_addr().unwrap());
        let system1 = system1(Some(client(&endpoint)), 1, 1000);
        let budget = Cell::new(system1.budget());
        let request = system1.admit(&budget, VALID).unwrap();
        let held = system1.permits.acquire().await.unwrap();
        let cancellation = CancellationToken::new();
        let mut decision = std::pin::pin!(system1.decide(&request, || {
            if cancellation.is_cancelled() {
                Err("cancelled")
            } else {
                Ok(())
            }
        }));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), decision.as_mut())
                .await
                .is_err()
        );
        cancellation.cancel();
        drop(held);
        let result = tokio::time::timeout(Duration::from_secs(5), decision)
            .await
            .unwrap();
        assert!(matches!(result, Err("cancelled")));
        assert_eq!(
            listener.accept().err().map(|error| error.kind()),
            Some(ErrorKind::WouldBlock)
        );
    }
}
