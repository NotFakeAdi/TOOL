//! A deliberately slow JSON-RPC client: one request at a time, paced, with
//! bounded retries on rate limiting. Speed is not a goal; not being a burden
//! on a free public endpoint is.

use std::cell::Cell;
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Minimum spacing between requests.
const PACE: Duration = Duration::from_millis(250);
/// Attempts per request before giving up.
const ATTEMPTS: u32 = 6;

#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    #[error("{method}: transport failed after {attempts} attempts: {last}")]
    Transport {
        method: String,
        attempts: u32,
        last: String,
    },
    #[error("{method}: RPC error {error}")]
    Rpc { method: String, error: Value },
    #[error("{method}: response had no result")]
    NoResult { method: String },
}

pub struct Rpc {
    endpoint: String,
    last: Cell<Option<Instant>>,
}

impl Rpc {
    pub const fn new(endpoint: String) -> Self {
        Self {
            endpoint,
            last: Cell::new(None),
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn pace(&self) {
        if let Some(last) = self.last.get() {
            let elapsed = last.elapsed();
            if elapsed < PACE {
                sleep(PACE - elapsed);
            }
        }
        self.last.set(Some(Instant::now()));
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut last = String::new();
        for attempt in 0..ATTEMPTS {
            self.pace();
            match ureq::post(&self.endpoint)
                .header("content-type", "application/json")
                .send_json(&body)
            {
                Ok(mut response) => match response.body_mut().read_json::<Value>() {
                    Ok(doc) => {
                        if let Some(error) = doc.get("error") {
                            // -32429 / 429-style throttling is retried; any
                            // other RPC error is an answer, not a transport
                            // problem.
                            let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                            if code == 429 || code == -32429 {
                                last = error.to_string();
                                sleep(Duration::from_secs(2 << attempt));
                                continue;
                            }
                            return Err(RpcError::Rpc {
                                method: method.to_owned(),
                                error: error.clone(),
                            });
                        }
                        return doc
                            .get("result")
                            .cloned()
                            .ok_or_else(|| RpcError::NoResult {
                                method: method.to_owned(),
                            });
                    }
                    Err(err) => last = err.to_string(),
                },
                Err(err) => last = err.to_string(),
            }
            sleep(Duration::from_secs(2 << attempt));
        }
        Err(RpcError::Transport {
            method: method.to_owned(),
            attempts: ATTEMPTS,
            last,
        })
    }
}
