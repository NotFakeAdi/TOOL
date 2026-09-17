//! The operator API.
//!
//! - Reads engine status from the bus; never holds keys, never talks to a
//!   cluster, never signs. It depends on `tool-protocol` and `tool-bus`
//!   only (enforced by `cargo xtask check`).
//! - Every request but `/api/health` needs a bearer token. Tokens are stored
//!   as blake3 hashes with an actor name and a role: viewers read, operators
//!   may also send commands.
//! - Commands are the bounded set in `tool_protocol::control`; unknown
//!   fields or commands are rejected before anything is published. There is
//!   no route that accepts transaction bytes, instructions or destinations.
//! - Every command attempt is audited (actor, command, result).
//! - Unknown state is reported as unknown: an engine that has published no
//!   status returns 404, never an empty or zeroed status.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use tool_bus::Bus;
use tool_protocol::bus::{
    CommandEnvelope, CommandResult, QueryEnvelope, QueryResult, query_subjects, subjects,
};
use tool_protocol::control::Command;

/// A role.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Read-only.
    Viewer,
    /// May send commands.
    Operator,
}

/// A credential entry: the token itself is never stored.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenEntry {
    /// blake3 of the token, hex.
    pub blake3: String,
    /// Actor name recorded in audits.
    pub actor: String,
    /// Role.
    pub role: Role,
}

/// API configuration.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiConfig {
    /// Listen address.
    pub listen: String,
    /// NATS URL.
    pub nats_url: String,
    /// Engine ids served.
    pub engines: Vec<String>,
    /// Credentials.
    pub tokens: Vec<TokenEntry>,
    /// Dashboard build directory.
    pub dashboard_dir: Option<String>,
    /// Command audit log (JSON lines).
    pub audit_log: Option<String>,
    /// Commands per actor per minute.
    pub commands_per_minute: usize,
    /// Command reply timeout.
    pub command_timeout_ms: u64,
}

/// The hash stored for a token.
#[must_use]
pub fn token_hash(token: &str) -> String {
    blake3::hash(token.as_bytes()).to_hex().to_string()
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Shared state.
pub struct AppState {
    bus: Arc<dyn Bus>,
    engines: Vec<String>,
    tokens: Vec<TokenEntry>,
    statuses: RwLock<BTreeMap<String, (Instant, Arc<Bytes>)>>,
    recent_commands: Mutex<BTreeMap<String, VecDeque<Instant>>>,
    per_minute: usize,
    timeout: Duration,
    dashboard: Option<PathBuf>,
    audit: Option<Mutex<std::fs::File>>,
}

impl AppState {
    /// State over a bus.
    ///
    /// # Errors
    /// I/O opening the audit log.
    pub fn new(bus: Arc<dyn Bus>, config: &ApiConfig) -> std::io::Result<Arc<Self>> {
        let audit = config
            .audit_log
            .as_ref()
            .map(|p| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .map(Mutex::new)
            })
            .transpose()?;
        Ok(Arc::new(Self {
            bus,
            engines: config.engines.clone(),
            tokens: config.tokens.clone(),
            statuses: RwLock::new(BTreeMap::new()),
            recent_commands: Mutex::new(BTreeMap::new()),
            per_minute: config.commands_per_minute.max(1),
            timeout: Duration::from_millis(config.command_timeout_ms.max(100)),
            dashboard: config.dashboard_dir.as_ref().map(PathBuf::from),
            audit,
        }))
    }

    fn authenticate(&self, headers: &HeaderMap) -> Option<&TokenEntry> {
        let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let token = value.strip_prefix("Bearer ")?;
        let hash = token_hash(token);
        self.tokens
            .iter()
            .find(|t| same(t.blake3.as_bytes(), hash.as_bytes()))
    }

    fn audit(&self, actor: &str, engine: &str, command: &Command, result: &str) {
        let Some(file) = &self.audit else { return };
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let line = serde_json::json!({"unix": unix, "actor": actor, "engine": engine, "command": command, "result": result});
        if let Ok(mut f) = file.lock() {
            let _ = writeln!(f, "{line}");
        }
    }

    fn allow_command(&self, actor: &str) -> bool {
        let Ok(mut recent) = self.recent_commands.lock() else {
            return false;
        };
        let window = recent.entry(actor.to_owned()).or_default();
        let now = Instant::now();
        while window
            .front()
            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60))
        {
            window.pop_front();
        }
        if window.len() >= self.per_minute {
            return false;
        }
        window.push_back(now);
        true
    }
}

/// Subscribe to every engine's status subject and keep the latest.
///
/// # Errors
/// The bus error.
pub fn listen_statuses(state: &Arc<AppState>) -> Result<(), tool_bus::BusError> {
    for engine in &state.engines {
        let (status, _, _) = subjects(engine);
        let mut rx = state.bus.subscribe(&status)?;
        let state = state.clone();
        let engine = engine.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(payload) => {
                        if let Ok(mut s) = state.statuses.write() {
                            s.insert(
                                engine.clone(),
                                (Instant::now(), Arc::new(Bytes::from(payload))),
                            );
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
    Ok(())
}

fn json(status: StatusCode, value: serde_json::Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

fn unauthorized() -> Response {
    json(
        StatusCode::UNAUTHORIZED,
        serde_json::json!({"error": "missing or invalid bearer token"}),
    )
}

async fn health() -> Response {
    json(StatusCode::OK, serde_json::json!({"ok": true}))
}

async fn engines(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if state.authenticate(&headers).is_none() {
        return unauthorized();
    }
    let statuses = state.statuses.read().map(|s| s.clone()).unwrap_or_default();
    let list: Vec<serde_json::Value> = state
        .engines
        .iter()
        .map(|e| match statuses.get(e) {
            Some((at, _)) => serde_json::json!({"id": e, "status_age_ms": u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX)}),
            None => serde_json::json!({"id": e, "status_age_ms": null}),
        })
        .collect();
    json(StatusCode::OK, serde_json::Value::Array(list))
}

async fn status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(engine): UrlPath<String>,
) -> Response {
    if state.authenticate(&headers).is_none() {
        return unauthorized();
    }
    let found = state
        .statuses
        .read()
        .ok()
        .and_then(|s| s.get(&engine).cloned());
    match found {
        Some((at, body)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/json".to_owned()),
                (
                    header::HeaderName::from_static("x-status-age-ms"),
                    at.elapsed().as_millis().to_string(),
                ),
            ],
            (*body).clone(),
        )
            .into_response(),
        None => json(
            StatusCode::NOT_FOUND,
            serde_json::json!({"error": format!("no status received from engine '{engine}'")}),
        ),
    }
}

async fn command(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(engine): UrlPath<String>,
    body: Bytes,
) -> Response {
    let Some(credential) = state.authenticate(&headers).cloned() else {
        return unauthorized();
    };
    if credential.role != Role::Operator {
        return json(
            StatusCode::FORBIDDEN,
            serde_json::json!({"error": "operator role required"}),
        );
    }
    if !state.engines.contains(&engine) {
        return json(
            StatusCode::NOT_FOUND,
            serde_json::json!({"error": "unknown engine"}),
        );
    }
    let command: Command = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => {
            return json(
                StatusCode::UNPROCESSABLE_ENTITY,
                serde_json::json!({"error": format!("not a command: {e}")}),
            );
        }
    };
    if !state.allow_command(&credential.actor) {
        state.audit(&credential.actor, &engine, &command, "rate limited");
        return json(
            StatusCode::TOO_MANY_REQUESTS,
            serde_json::json!({"error": "command rate limit"}),
        );
    }
    let id =
        blake3::hash(format!("{}{:?}{}", credential.actor, Instant::now(), body.len()).as_bytes())
            .to_hex()[..16]
            .to_owned();
    let (_, command_subject, result_subject) = subjects(&engine);
    let mut results = match state.bus.subscribe(&result_subject) {
        Ok(r) => r,
        Err(e) => {
            return json(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error": e.to_string()}),
            );
        }
    };
    let envelope = CommandEnvelope {
        id: id.clone(),
        actor: credential.actor.clone(),
        command: command.clone(),
    };
    let payload = match serde_json::to_vec(&envelope) {
        Ok(p) => p,
        Err(e) => {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": e.to_string()}),
            );
        }
    };
    if let Err(e) = state.bus.publish(&command_subject, payload) {
        state.audit(&credential.actor, &engine, &command, "bus publish failed");
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error": e.to_string()}),
        );
    }
    let wait = async {
        loop {
            match results.recv().await {
                Ok(payload) => {
                    if let Ok(r) = serde_json::from_slice::<CommandResult>(&payload)
                        && r.id == id
                    {
                        return Some(r);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    };
    match tokio::time::timeout(state.timeout, wait).await {
        Ok(Some(r)) => {
            state.audit(
                &credential.actor,
                &engine,
                &command,
                &format!("ok={} {}", r.ok, r.message),
            );
            let code = if r.ok {
                StatusCode::OK
            } else {
                StatusCode::CONFLICT
            };
            json(code, serde_json::json!({"ok": r.ok, "message": r.message}))
        }
        _ => {
            state.audit(
                &credential.actor,
                &engine,
                &command,
                "no reply before timeout",
            );
            json(
                StatusCode::GATEWAY_TIMEOUT,
                serde_json::json!({"error": "engine did not reply; the command may or may not have been applied, check status"}),
            )
        }
    }
}

async fn query(
    state: Arc<AppState>,
    headers: &HeaderMap,
    engine: String,
    kind: &str,
    key: String,
) -> Response {
    if state.authenticate(headers).is_none() {
        return unauthorized();
    }
    if !state.engines.contains(&engine) {
        return json(
            StatusCode::NOT_FOUND,
            serde_json::json!({"error": "unknown engine"}),
        );
    }
    if key.len() > 64 || !key.chars().all(|c| c.is_ascii_alphanumeric()) {
        return json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": "not a base58 address"}),
        );
    }
    let id = blake3::hash(format!("{kind}{key}{:?}", Instant::now()).as_bytes()).to_hex()[..16]
        .to_owned();
    let (query_subject, answer_subject) = query_subjects(&engine);
    let mut answers = match state.bus.subscribe(&answer_subject) {
        Ok(r) => r,
        Err(e) => {
            return json(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error": e.to_string()}),
            );
        }
    };
    let envelope = QueryEnvelope {
        id: id.clone(),
        kind: kind.to_owned(),
        key,
    };
    let Ok(payload) = serde_json::to_vec(&envelope) else {
        return json(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({"error": "encode"}),
        );
    };
    if let Err(e) = state.bus.publish(&query_subject, payload) {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({"error": e.to_string()}),
        );
    }
    let wait = async {
        loop {
            match answers.recv().await {
                Ok(p) => {
                    if let Ok(r) = serde_json::from_slice::<QueryResult>(&p)
                        && r.id == id
                    {
                        return Some(r);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    };
    match tokio::time::timeout(state.timeout, wait).await {
        Ok(Some(QueryResult { error: Some(e), .. })) => {
            json(StatusCode::BAD_REQUEST, serde_json::json!({"error": e}))
        }
        Ok(Some(QueryResult { data: Some(d), .. })) => json(StatusCode::OK, d),
        Ok(Some(_)) => json(
            StatusCode::NOT_FOUND,
            serde_json::json!({"error": "nothing observed for this address"}),
        ),
        _ => json(
            StatusCode::GATEWAY_TIMEOUT,
            serde_json::json!({"error": "engine did not answer"}),
        ),
    }
}

async fn token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath((engine, mint)): UrlPath<(String, String)>,
) -> Response {
    query(state, &headers, engine, "token", mint).await
}

async fn wallet(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath((engine, address)): UrlPath<(String, String)>,
) -> Response {
    query(state, &headers, engine, "wallet", address).await
}

fn content_type(path: &Path) -> Option<&'static str> {
    Some(match path.extension()?.to_str()? {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        _ => return None,
    })
}

async fn dashboard(State(state): State<Arc<AppState>>, UrlPath(path): UrlPath<String>) -> Response {
    serve(&state, &path)
}

async fn index(State(state): State<Arc<AppState>>) -> Response {
    serve(&state, "index.html")
}

fn serve(state: &AppState, requested: &str) -> Response {
    let Some(root) = &state.dashboard else {
        return (StatusCode::NOT_FOUND, "dashboard not configured").into_response();
    };
    let relative = Path::new(requested);
    if relative
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return (StatusCode::BAD_REQUEST, "invalid path").into_response();
    }
    let path = root.join(relative);
    let Some(kind) = content_type(&path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    match std::fs::read(&path) {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, kind),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'self'; frame-ancestors 'none'",
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// The router.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/engines", get(engines))
        .route("/api/engines/{engine}/status", get(status))
        .route("/api/engines/{engine}/commands", post(command))
        .route("/api/engines/{engine}/token/{mint}", get(token))
        .route("/api/engines/{engine}/wallet/{address}", get(wallet))
        .route("/", get(index))
        .route("/{*path}", get(dashboard))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(state)
}
