use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use reqwest::Url;
use serde_json::json;

use crate::decisions;
use crate::roc::Interpreter;
use crate::system1::System1;

pub(super) fn interpreter() -> &'static Interpreter {
    static INTERPRETER: OnceLock<Interpreter> = OnceLock::new();
    INTERPRETER.get_or_init(|| Interpreter::load().unwrap())
}

pub(super) fn system1(
    client: Option<decisions::Client>,
    concurrency: usize,
    calls: u32,
    input_bytes: usize,
) -> Arc<System1> {
    Arc::new(System1::new(
        client,
        concurrency,
        NonZeroU32::new(calls).unwrap(),
        NonZeroUsize::new(input_bytes).unwrap(),
    ))
}

#[derive(Default)]
pub(super) struct Fixture {
    pub(super) received: AtomicUsize,
    active: AtomicUsize,
    peak: AtomicUsize,
    pub(super) dropped: AtomicUsize,
    finished: Mutex<Vec<String>>,
    timeline: Mutex<Vec<Instant>>,
}

pub(super) struct Provider {
    fixture: Arc<Fixture>,
    url: Url,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Provider {
    pub(super) async fn start() -> Self {
        let fixture = Arc::new(Fixture::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let router = axum::Router::new()
            .route("/", axum::routing::post(respond))
            .with_state(Arc::clone(&fixture));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            fixture,
            url,
            server,
        }
    }

    pub(super) fn client(&self) -> decisions::Client {
        decisions::Client::local(self.url.clone(), Duration::from_secs(10))
    }

    pub(super) fn system1(
        &self,
        concurrency: usize,
        calls: u32,
        input_bytes: usize,
    ) -> Arc<System1> {
        system1(Some(self.client()), concurrency, calls, input_bytes)
    }

    pub(super) fn received(&self) -> usize {
        self.fixture.received.load(Ordering::SeqCst)
    }

    pub(super) fn peak(&self) -> usize {
        self.fixture.peak.load(Ordering::SeqCst)
    }

    pub(super) fn finished(&self) -> Vec<String> {
        self.fixture.finished.lock().unwrap().clone()
    }

    pub(super) fn busy(&self) -> Duration {
        let timeline = self.fixture.timeline.lock().unwrap();
        timeline
            .iter()
            .max()
            .unwrap()
            .duration_since(*timeline.iter().min().unwrap())
    }

    pub(super) async fn wait_for(&self, condition: impl Fn(&Fixture) -> bool) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while !condition(&self.fixture) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("provider fixture condition was not reached");
    }
}

struct InFlight<'a> {
    fixture: &'a Fixture,
    completed: bool,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.fixture.active.fetch_sub(1, Ordering::SeqCst);
        if !self.completed {
            self.fixture.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn answer(question: &serde_json::Value, value: f64) -> serde_json::Value {
    match question["type"].as_str() {
        Some("choice") => {
            let choice = question["criteria"]
                .as_object()
                .and_then(|criteria| criteria.keys().next())
                .cloned()
                .unwrap_or_default();
            json!({ "type": "choice", "choice": choice })
        }
        Some("score") => json!({ "type": "score", "score": 0 }),
        _ => json!({ "type": "noul", "noul": value }),
    }
}

async fn respond(State(fixture): State<Arc<Fixture>>, body: Bytes) -> axum::response::Response {
    let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
    fixture.received.fetch_add(1, Ordering::SeqCst);
    fixture.timeline.lock().unwrap().push(Instant::now());
    let active = fixture.active.fetch_add(1, Ordering::SeqCst) + 1;
    fixture.peak.fetch_max(active, Ordering::SeqCst);
    let mut in_flight = InFlight {
        fixture: &fixture,
        completed: false,
    };
    let state = &request["state"];
    let outcome = state["outcome"].as_str().unwrap_or("noul");
    let label = state["label"].as_str().unwrap_or_default().to_owned();
    let delay = state["delay_ms"].as_f64().unwrap_or_default();
    let value = state["value"].as_f64().unwrap_or(0.5);
    tokio::time::sleep(Duration::from_secs_f64(delay / 1000.0)).await;
    match outcome {
        "hang" => std::future::pending::<()>().await,
        "fail" => {
            in_flight.completed = true;
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        _ => {}
    }
    let id = match outcome {
        "large" => "x".repeat(label.parse().unwrap()),
        _ => label.clone(),
    };
    let answers: serde_json::Map<_, _> = request["questions"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, question)| {
            let answer = match outcome {
                "refusal" => json!({ "type": "refusal" }),
                _ => answer(question, value),
            };
            (name.clone(), answer)
        })
        .collect();
    in_flight.completed = true;
    fixture.finished.lock().unwrap().push(label);
    fixture.timeline.lock().unwrap().push(Instant::now());
    json!({
        "id": id,
        "model": "fixture",
        "provider": null,
        "answers": answers,
        "usage": { "input_tokens": 1, "output_tokens": 1 },
    })
    .to_string()
    .into_response()
}
