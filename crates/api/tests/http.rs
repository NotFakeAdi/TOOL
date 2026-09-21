//! The API over an in-process bus with a scripted engine on the other side.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tool_api::{ApiConfig, AppState, Role, TokenEntry, listen_statuses, router, token_hash};
use tool_bus::{Bus, InProcBus};
use tool_protocol::bus::{CommandEnvelope, CommandResult, subjects};
use tower::ServiceExt;

fn config(audit: &std::path::Path, dashboard: &std::path::Path) -> ApiConfig {
    ApiConfig {
        listen: "127.0.0.1:0".into(),
        nats_url: "unused".into(),
        engines: vec!["e1".into()],
        tokens: vec![
            TokenEntry {
                blake3: token_hash("viewer-token"),
                actor: "viewer".into(),
                role: Role::Viewer,
            },
            TokenEntry {
                blake3: token_hash("operator-token"),
                actor: "ops".into(),
                role: Role::Operator,
            },
        ],
        dashboard_dir: Some(dashboard.display().to_string()),
        audit_log: Some(audit.display().to_string()),
        commands_per_minute: 3,
        command_timeout_ms: 500,
    }
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn auth_roles_status_commands_audit_and_no_transaction_route() {
    let dir = std::env::temp_dir().join(format!("tool-api-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("dash")).unwrap();
    std::fs::write(
        dir.join("dash/index.html"),
        "<!doctype html><title>t</title>",
    )
    .unwrap();
    std::fs::write(dir.join("secret.txt"), "outside").unwrap();
    let bus = Arc::new(InProcBus::new(64));
    let state = AppState::new(
        bus.clone(),
        &config(&dir.join("audit.jsonl"), &dir.join("dash")),
    )
    .unwrap();
    listen_statuses(&state).unwrap();
    let app = router(state);

    // A scripted engine: answers commands, refusing any mode raise.
    let (status_subject, command_subject, result_subject) = subjects("e1");
    let mut commands = bus.subscribe(&command_subject).unwrap();
    let engine_bus = bus.clone();
    tokio::spawn(async move {
        while let Ok(payload) = commands.recv().await {
            let env: CommandEnvelope = serde_json::from_slice(&payload).unwrap();
            let ok = !matches!(env.command, tool_protocol::control::Command::SetMode { .. });
            let result = CommandResult {
                id: env.id,
                ok,
                message: format!("handled for {}", env.actor),
            };
            engine_bus
                .publish(&result_subject, serde_json::to_vec(&result).unwrap())
                .unwrap();
        }
    });

    assert_eq!(
        call(&app, "GET", "/api/health", None, "").await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&app, "GET", "/api/engines", None, "").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&app, "GET", "/api/engines", Some("wrong"), "").await.0,
        StatusCode::UNAUTHORIZED
    );

    // No status yet: unknown, not empty.
    let (code, body) = call(
        &app,
        "GET",
        "/api/engines/e1/status",
        Some("viewer-token"),
        "",
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND, "{body}");
    bus.publish(&status_subject, br#"{"engine_id":"e1","slot":5}"#.to_vec())
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (code, body) = call(
        &app,
        "GET",
        "/api/engines/e1/status",
        Some("viewer-token"),
        "",
    )
    .await;
    assert_eq!((code, body.contains("\"slot\":5")), (StatusCode::OK, true));

    let pause = r#"{"command":"pause"}"#;
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/engines/e1/commands",
            Some("viewer-token"),
            pause
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (code, body) = call(
        &app,
        "POST",
        "/api/engines/e1/commands",
        Some("operator-token"),
        pause,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(body.contains("handled for ops"));
    let (code, _) = call(
        &app,
        "POST",
        "/api/engines/e1/commands",
        Some("operator-token"),
        r#"{"command":"set_mode","strategy":"s","mode":"live"}"#,
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT);

    // Anything that is not a bounded command never reaches the bus.
    for hostile in [
        r#"{"command":"sign","transaction":"AQID"}"#,
        r#"{"command":"pause","bytes":"AQID"}"#,
        r#"not json"#,
    ] {
        assert_eq!(
            call(
                &app,
                "POST",
                "/api/engines/e1/commands",
                Some("operator-token"),
                hostile
            )
            .await
            .0,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{hostile}"
        );
    }
    for route in [
        "/api/sign",
        "/api/engines/e1/transactions",
        "/api/engines/e1/submit",
    ] {
        let code = call(&app, "POST", route, Some("operator-token"), "{}")
            .await
            .0;
        assert!(
            code == StatusCode::NOT_FOUND || code == StatusCode::METHOD_NOT_ALLOWED,
            "{route}: {code}"
        );
    }
    // Rate limit: 3 well-formed commands per minute; two used above, so
    // one more is accepted and the next refused.
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/engines/e1/commands",
            Some("operator-token"),
            pause
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/engines/e1/commands",
            Some("operator-token"),
            pause
        )
        .await
        .0,
        StatusCode::TOO_MANY_REQUESTS
    );

    // Dashboard files, and no escape from the dashboard root.
    assert_eq!(call(&app, "GET", "/", None, "").await.0, StatusCode::OK);
    assert_ne!(
        call(&app, "GET", "/../secret.txt", None, "").await.0,
        StatusCode::OK
    );
    assert_ne!(
        call(&app, "GET", "/%2e%2e/secret.txt", None, "").await.0,
        StatusCode::OK
    );

    let audit = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
    assert_eq!(audit.lines().count(), 4, "{audit}");
    assert!(audit.contains("rate limited"));
    assert!(audit.contains("\"actor\":\"ops\""));
    assert!(
        !audit.contains("operator-token"),
        "tokens never reach the audit"
    );
}

#[tokio::test]
async fn an_engine_that_does_not_answer_times_out_honestly() {
    let dir = std::env::temp_dir().join(format!("tool-api-timeout-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bus = Arc::new(InProcBus::new(8));
    let state = AppState::new(bus, &config(&dir.join("a.jsonl"), &dir)).unwrap();
    let app = router(state);
    let (code, body) = call(
        &app,
        "POST",
        "/api/engines/e1/commands",
        Some("operator-token"),
        r#"{"command":"pause"}"#,
    )
    .await;
    assert_eq!(code, StatusCode::GATEWAY_TIMEOUT);
    assert!(body.contains("may or may not"));
}

#[tokio::test]
async fn intelligence_queries_are_answered_or_reported_unknown() {
    let dir = std::env::temp_dir().join(format!("tool-api-query-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bus = Arc::new(InProcBus::new(16));
    let state = AppState::new(bus.clone(), &config(&dir.join("a.jsonl"), &dir)).unwrap();
    let app = router(state);
    let (query_subject, answer_subject) = tool_protocol::bus::query_subjects("e1");
    let mut queries = bus.subscribe(&query_subject).unwrap();
    let engine_bus = bus.clone();
    tokio::spawn(async move {
        while let Ok(p) = queries.recv().await {
            let q: tool_protocol::bus::QueryEnvelope = serde_json::from_slice(&p).unwrap();
            let data = (q.kind == "token")
                .then(|| serde_json::json!({"mint": q.key, "observed_holders": null}));
            let r = tool_protocol::bus::QueryResult {
                id: q.id,
                error: None,
                data,
            };
            engine_bus
                .publish(&answer_subject, serde_json::to_vec(&r).unwrap())
                .unwrap();
        }
    });
    let mint = "So11111111111111111111111111111111111111112";
    let (code, body) = call(
        &app,
        "GET",
        &format!("/api/engines/e1/token/{mint}"),
        Some("viewer-token"),
        "",
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(
        body.contains("\"observed_holders\":null"),
        "unknown stays null: {body}"
    );
    let (code, _) = call(
        &app,
        "GET",
        &format!("/api/engines/e1/wallet/{mint}"),
        Some("viewer-token"),
        "",
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    let (code, _) = call(
        &app,
        "GET",
        "/api/engines/e1/token/not%20base58!",
        Some("viewer-token"),
        "",
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("/api/engines/e1/token/{mint}"),
            None,
            ""
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn the_deployment_example_parses() {
    let text = include_str!("../../../deploy/config/api.example.toml");
    let config: ApiConfig =
        toml::from_str(text).expect("deploy/config/api.example.toml must stay valid");
    assert_eq!(config.engines, vec!["engine-a".to_string()]);
    assert!(
        config.listen.starts_with("127.0.0.1:"),
        "loopback by default"
    );
    assert!(config.tokens.iter().any(|t| t.role == Role::Viewer));
}
