//! Solana JSON-RPC and Jito block-engine clients.
//!
//! Network clients for the execution side of the engine: blockhashes and
//! block height, simulation, submission, signature and bundle status, and the
//! transaction metadata reconciliation reads. Strategies can never reach this
//! crate (xtask dependency rules).
//!
//! Every failure is typed. The distinction that matters most to the caller is
//! whether a submission may already have reached a server: a transport error
//! or 5xx after sending is **not** proof the transaction was not accepted, so
//! the lifecycle treats it as pending (05-tx-lifecycle.md §1), and only ever
//! resends identical bytes.

pub mod jito;
pub mod solana;

use std::time::Duration;

use serde_json::{Value, json};
use thiserror::Error;

pub use jito::{BundleStatus, InflightState, InflightStatus, JitoClient, TipFloor};
pub use solana::{AccountData, Commitment, SignatureStatus, Simulation, SolanaRpc};

/// Transport and protocol failures.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum RpcError {
    /// HTTP 429 or JSON-RPC throttling.
    #[error("{method}: rate limited")]
    RateLimited {
        /// The method.
        method: String,
    },
    /// HTTP 5xx.
    #[error("{method}: server error {status}")]
    Server {
        /// The method.
        method: String,
        /// HTTP status.
        status: u16,
    },
    /// Another non-success HTTP status.
    #[error("{method}: HTTP {status}")]
    Http {
        /// The method.
        method: String,
        /// HTTP status.
        status: u16,
    },
    /// The request could not be completed (connect, timeout, reset).
    #[error("{method}: transport: {reason}")]
    Transport {
        /// The method.
        method: String,
        /// What happened.
        reason: String,
    },
    /// A JSON-RPC error object: the server answered and refused.
    #[error("{method}: RPC error {code}: {message}")]
    Rpc {
        /// The method.
        method: String,
        /// JSON-RPC error code.
        code: i64,
        /// Message.
        message: String,
        /// Extra data, when present.
        data: Option<Value>,
    },
    /// The response did not have the documented shape.
    #[error("{method}: malformed response: {reason}")]
    Malformed {
        /// The method.
        method: String,
        /// What was wrong.
        reason: String,
    },
}

impl RpcError {
    /// Whether retrying the same request (identical bytes, for submissions)
    /// is appropriate: throttling, 5xx and transport failures.
    #[must_use]
    pub const fn is_transient(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. } | Self::Server { .. } | Self::Transport { .. }
        )
    }

    /// Whether the request may have reached a server that acted on it.
    /// Only an explicit answer (an RPC error or a 4xx) proves it did not.
    #[must_use]
    pub const fn may_have_been_accepted(&self) -> bool {
        matches!(
            self,
            Self::Server { .. } | Self::Transport { .. } | Self::Malformed { .. }
        )
    }

    pub(crate) fn malformed(method: &str, reason: impl Into<String>) -> Self {
        Self::Malformed {
            method: method.to_owned(),
            reason: reason.into(),
        }
    }
}

/// Sends one JSON body and returns the JSON response. A trait so the
/// lifecycle can be tested against scripted server behaviour (429, 5xx,
/// timeouts) without a network.
pub trait Transport: Send + Sync {
    /// POST `body` to `url`.
    ///
    /// # Errors
    /// [`RpcError`] with `method` filled in.
    fn post(&self, url: &str, method: &str, body: &Value) -> Result<Value, RpcError>;

    /// GET `url`.
    ///
    /// # Errors
    /// [`RpcError`].
    fn get(&self, url: &str, what: &str) -> Result<Value, RpcError>;
}

/// HTTPS transport (rustls), with a request timeout and connection reuse.
pub struct HttpTransport {
    agent: ureq::Agent,
}

impl HttpTransport {
    /// A transport with the given per-request timeout.
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build()
            .into();
        Self { agent }
    }

    fn read(
        method: &str,
        result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<Value, RpcError> {
        let mut response = result.map_err(|e| RpcError::Transport {
            method: method.to_owned(),
            reason: e.to_string(),
        })?;
        let status = response.status().as_u16();
        match status {
            200..=299 => {}
            429 => {
                return Err(RpcError::RateLimited {
                    method: method.to_owned(),
                });
            }
            500..=599 => {
                return Err(RpcError::Server {
                    method: method.to_owned(),
                    status,
                });
            }
            _ => {
                return Err(RpcError::Http {
                    method: method.to_owned(),
                    status,
                });
            }
        }
        response
            .body_mut()
            .read_json::<Value>()
            .map_err(|e| RpcError::malformed(method, e.to_string()))
    }
}

impl Transport for HttpTransport {
    fn post(&self, url: &str, method: &str, body: &Value) -> Result<Value, RpcError> {
        Self::read(
            method,
            self.agent
                .post(url)
                .header("content-type", "application/json")
                .send_json(body),
        )
    }

    fn get(&self, url: &str, what: &str) -> Result<Value, RpcError> {
        Self::read(what, self.agent.get(url).call())
    }
}

/// Make one JSON-RPC call and return its `result`.
pub(crate) fn call(
    transport: &dyn Transport,
    url: &str,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let doc = transport.post(url, method, &body)?;
    if let Some(error) = doc.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        if code == 429 || code == -32429 {
            return Err(RpcError::RateLimited {
                method: method.to_owned(),
            });
        }
        return Err(RpcError::Rpc {
            method: method.to_owned(),
            code,
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            data: error.get("data").cloned(),
        });
    }
    doc.get("result")
        .cloned()
        .ok_or_else(|| RpcError::malformed(method, "no result"))
}

/// A decimal JSON number of SOL (plain or exponent notation, e.g. `6e-06`)
/// as exact lamports, without floating point. Precision beyond one lamport is
/// truncated; negative or unrepresentable amounts are `None`.
pub(crate) fn sol_to_lamports(number: &serde_json::Number) -> Option<u64> {
    let text = number.to_string();
    if text.starts_with('-') {
        return None;
    }
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (text.as_str(), 0),
    };
    let (whole, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits: String = format!("{whole}{frac}");
    let value = digits.parse::<u128>().ok()?;
    // lamports = value x 10^(exponent - frac_len + 9)
    let scale = exponent - i32::try_from(frac.len()).ok()? + 9;
    let lamports = if scale >= 0 {
        value.checked_mul(10u128.checked_pow(u32::try_from(scale).ok()?)?)?
    } else {
        let divisor = 10u128.checked_pow(u32::try_from(-scale).ok()?);
        divisor.map_or(0, |d| value / d)
    };
    u64::try_from(lamports).ok()
}

#[cfg(test)]
pub(crate) mod scripted {
    //! A transport that returns scripted responses in order and records
    //! requests.
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::{RpcError, Transport, Value};

    #[derive(Default)]
    pub struct Scripted {
        pub responses: Mutex<VecDeque<Result<Value, RpcError>>>,
        pub requests: Mutex<Vec<(String, Value)>>,
    }

    impl Scripted {
        pub fn new(responses: Vec<Result<Value, RpcError>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                requests: Mutex::default(),
            }
        }
    }

    impl Transport for Scripted {
        fn post(&self, url: &str, _method: &str, body: &Value) -> Result<Value, RpcError> {
            self.requests
                .lock()
                .unwrap()
                .push((url.to_owned(), body.clone()));
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unscripted request")
        }
        fn get(&self, url: &str, _what: &str) -> Result<Value, RpcError> {
            self.requests
                .lock()
                .unwrap()
                .push((url.to_owned(), Value::Null));
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unscripted request")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sol_amounts_convert_exactly_without_floats() {
        let n = |t: &str| serde_json::from_str::<serde_json::Number>(t).unwrap();
        assert_eq!(sol_to_lamports(&n("0.000005")), Some(5_000));
        assert_eq!(sol_to_lamports(&n("1.5")), Some(1_500_000_000));
        assert_eq!(sol_to_lamports(&n("0.0000000019")), Some(1));
        assert_eq!(sol_to_lamports(&n("3")), Some(3_000_000_000));
        assert_eq!(sol_to_lamports(&n("6e-06")), Some(6_000));
        assert_eq!(sol_to_lamports(&n("1.2345e-3")), Some(1_234_500));
        assert_eq!(sol_to_lamports(&n("2E2")), Some(200_000_000_000));
        assert_eq!(sol_to_lamports(&n("1e-12")), Some(0));
        assert_eq!(sol_to_lamports(&n("-1")), None);
    }

    #[test]
    fn transient_and_maybe_accepted_are_distinct() {
        let server = RpcError::Server {
            method: "m".into(),
            status: 503,
        };
        let limited = RpcError::RateLimited { method: "m".into() };
        let answered = RpcError::Rpc {
            method: "m".into(),
            code: -32002,
            message: "x".into(),
            data: None,
        };
        assert!(server.is_transient() && server.may_have_been_accepted());
        assert!(limited.is_transient() && !limited.may_have_been_accepted());
        assert!(!answered.is_transient() && !answered.may_have_been_accepted());
    }

    #[test]
    fn transport_errors_never_carry_the_endpoint_secret() {
        // Paid providers put the API key in the query or the path.
        let t = HttpTransport::new(Duration::from_secs(2));
        for url in [
            "http://127.0.0.1:1/?api-key=SECRET-QUERY-TOKEN",
            "http://127.0.0.1:1/SECRET-PATH-TOKEN/",
            "http://user:SECRET-USERINFO@127.0.0.1:1/",
            "http://[not-a-host/?api-key=SECRET-BAD-URI",
        ] {
            let e = t
                .post(url, "getHealth", &serde_json::json!({}))
                .expect_err("nothing listens there");
            let text = format!("{e} {e:?}");
            assert!(!text.contains("SECRET"), "{url} leaked: {text}");
        }
    }
}
