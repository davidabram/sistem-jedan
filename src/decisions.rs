use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::config::Provider;

pub(super) const MAX_CALLS: u32 = 32;
pub(super) const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub(super) const MAX_CONCURRENT_REQUESTS: usize = 8;
pub(super) const MAX_QUESTION_NAME_BYTES: usize = 64;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("at most {MAX_CALLS} calls are allowed per execution")]
    CallLimit,
    #[error("input is not JSON-serializable")]
    Unserializable,
    #[error("serialized input exceeds {MAX_INPUT_BYTES} bytes")]
    InputTooLarge,
    #[error("invalid input: {0}")]
    Request(String),
    #[error("request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Decisions API returned HTTP {0}")]
    Status(StatusCode),
    #[error("invalid response: {0}")]
    Response(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    state: serde_json::Value,
    questions: BTreeMap<String, Question>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Question {
    Noul {
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        criteria: Option<NoulCriteria>,
    },
    Choice {
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
        criteria: BTreeMap<String, String>,
    },
    Score {
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
        criteria: Vec<String>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NoulCriteria {
    #[serde(rename = "true")]
    yes: String,
    #[serde(rename = "false")]
    no: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Response {
    id: Option<String>,
    model: String,
    provider: Option<String>,
    answers: BTreeMap<String, Answer>,
    usage: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Answer {
    Noul {
        noul: f64,
        confidence: Option<f64>,
    },
    Choice {
        choice: String,
        probabilities: Option<BTreeMap<String, f64>>,
        confidence: Option<f64>,
    },
    Score {
        score: f64,
        probabilities: Option<BTreeMap<String, f64>>,
        legend: Option<BTreeMap<String, String>>,
        confidence: Option<f64>,
    },
    Refusal,
}

impl Request {
    pub(super) fn parse(json: &str) -> Result<Self, Error> {
        let request: Self =
            serde_json::from_str(json).map_err(|error| Error::Request(error.to_string()))?;
        if !(request.state.is_string() || request.state.is_object() || request.state.is_array()) {
            return Err(Error::Request(
                "state must be a string, object or array".to_owned(),
            ));
        }
        if request.questions.is_empty() {
            return Err(Error::Request(
                "at least one question is required".to_owned(),
            ));
        }
        for (name, question) in &request.questions {
            if name.is_empty()
                || name.len() > MAX_QUESTION_NAME_BYTES
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err(Error::Request(format!(
                    "question name {name:?} must be 1 to {MAX_QUESTION_NAME_BYTES} ASCII letters, digits, underscores or hyphens"
                )));
            }
            let problem = match question {
                Question::Noul {
                    instructions: None,
                    criteria: None,
                } => "needs instructions or criteria",
                Question::Choice { criteria, .. } if criteria.len() < 2 => {
                    "needs at least 2 choices"
                }
                Question::Score { criteria, .. } if criteria.len() < 2 => "needs at least 2 levels",
                _ => continue,
            };
            return Err(Error::Request(format!("question {name:?} {problem}")));
        }
        Ok(request)
    }
}

impl Response {
    fn check(&self, request: &Request) -> Result<(), Error> {
        let invalid = |message: String| Err(Error::Response(message));
        if let Some(name) = self
            .answers
            .keys()
            .find(|name| !request.questions.contains_key(*name))
        {
            return invalid(format!("answer for unknown question {name:?}"));
        }
        for (name, question) in &request.questions {
            let Some(answer) = self.answers.get(name) else {
                return invalid(format!("no answer for question {name:?}"));
            };
            let probabilities: Vec<f64> = match (question, answer) {
                (_, Answer::Refusal) => Vec::new(),
                (Question::Noul { .. }, Answer::Noul { noul, confidence }) => {
                    [*noul].into_iter().chain(*confidence).collect()
                }
                (
                    Question::Choice { criteria, .. },
                    Answer::Choice {
                        choice,
                        probabilities,
                        confidence,
                    },
                ) => {
                    if !criteria.contains_key(choice) {
                        return invalid(format!("question {name:?} chose unknown {choice:?}"));
                    }
                    if let Some(key) = probabilities
                        .iter()
                        .flat_map(BTreeMap::keys)
                        .find(|key| !criteria.contains_key(*key))
                    {
                        return invalid(format!(
                            "question {name:?} has probability for unknown choice {key:?}"
                        ));
                    }
                    probabilities
                        .iter()
                        .flat_map(BTreeMap::values)
                        .copied()
                        .chain(*confidence)
                        .collect()
                }
                (
                    Question::Score { criteria, .. },
                    Answer::Score {
                        score,
                        probabilities,
                        legend,
                        confidence,
                    },
                ) => {
                    let max = criteria.len() - 1;
                    #[allow(clippy::cast_precision_loss)]
                    if !(0.0..=max as f64).contains(score) {
                        return invalid(format!(
                            "question {name:?} has score {score} outside 0 to {max}"
                        ));
                    }
                    let is_level = |key: &String| {
                        key.parse::<usize>()
                            .is_ok_and(|level| level <= max && level.to_string() == *key)
                    };
                    if let Some(key) = probabilities
                        .iter()
                        .flat_map(BTreeMap::keys)
                        .find(|key| !is_level(key))
                    {
                        return invalid(format!(
                            "question {name:?} has probability for invalid level {key:?}"
                        ));
                    }
                    if let Some(key) = legend
                        .iter()
                        .flat_map(BTreeMap::keys)
                        .find(|key| !is_level(key))
                    {
                        return invalid(format!(
                            "question {name:?} has legend for invalid level {key:?}"
                        ));
                    }
                    probabilities
                        .iter()
                        .flat_map(BTreeMap::values)
                        .copied()
                        .chain(*confidence)
                        .collect()
                }
                _ => {
                    return invalid(format!("question {name:?} got an answer of the wrong type"));
                }
            };
            if let Some(value) = probabilities.iter().find(|p| !(0.0..=1.0).contains(*p)) {
                return invalid(format!(
                    "question {name:?} has probability {value} outside 0 to 1"
                ));
            }
        }
        Ok(())
    }
}

pub(super) struct Client {
    http: reqwest::Client,
    provider: Provider,
    requests: Semaphore,
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    #[serde(flatten)]
    request: &'a Request,
}

impl Client {
    pub(super) fn new(provider: Provider, timeout: Duration) -> reqwest::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(Policy::none())
            .build()?;
        Ok(Self {
            http,
            provider,
            requests: Semaphore::new(MAX_CONCURRENT_REQUESTS),
        })
    }

    pub(super) async fn decide(&self, request: &Request) -> Result<Response, Error> {
        let _permit = self.requests.acquire().await;
        let body = Body {
            model: &self.provider.model,
            request,
        };
        let mut response = self
            .http
            .post(&self.provider.endpoint)
            .bearer_auth(&self.provider.api_key)
            .json(&body)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(Error::Status(response.status()));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(Error::Response(format!(
                    "body exceeds {MAX_RESPONSE_BYTES} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        let decision: Response =
            serde_json::from_slice(&bytes).map_err(|error| Error::Response(error.to_string()))?;
        decision.check(request)?;
        Ok(decision)
    }
}
