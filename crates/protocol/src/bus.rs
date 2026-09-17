//! Bus subjects and command envelopes.

use serde::{Deserialize, Serialize};

use crate::control::Command;

/// A command as it travels on the bus.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandEnvelope {
    /// Correlation id.
    pub id: String,
    /// Authenticated actor (set by the API from the caller's credential).
    pub actor: String,
    /// The command.
    pub command: Command,
}

/// A command's result.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandResult {
    /// Correlation id.
    pub id: String,
    /// Accepted.
    pub ok: bool,
    /// Outcome message.
    pub message: String,
}

/// An intelligence query.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryEnvelope {
    /// Correlation id.
    pub id: String,
    /// `token` or `wallet`.
    pub kind: String,
    /// Base58 address.
    pub key: String,
}

/// A query's answer: `data` is `None` when nothing is known.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueryResult {
    /// Correlation id.
    pub id: String,
    /// Error, when the query itself was invalid.
    pub error: Option<String>,
    /// The view.
    pub data: Option<serde_json::Value>,
}

/// Query subjects: (query, answer).
#[must_use]
pub fn query_subjects(engine_id: &str) -> (String, String) {
    (
        format!("tool.engine.{engine_id}.query"),
        format!("tool.engine.{engine_id}.answer"),
    )
}

/// Bus subjects for an engine: (status, command, result).
#[must_use]
pub fn subjects(engine_id: &str) -> (String, String, String) {
    (
        format!("tool.engine.{engine_id}.status"),
        format!("tool.engine.{engine_id}.command"),
        format!("tool.engine.{engine_id}.result"),
    )
}
