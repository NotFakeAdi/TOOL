//! `api`: the operator API and dashboard server.
//!
//! ```text
//! api serve --config <file>
//! api hash-token            (reads a token on stdin, prints its blake3)
//! ```

use std::io::Read;
use std::process::ExitCode;
use std::sync::Arc;

use tool_api::{ApiConfig, AppState, listen_statuses, router, token_hash};
use tool_bus::nats::NatsBus;

fn fail(e: impl std::fmt::Display) -> ExitCode {
    eprintln!("error: {e}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("hash-token") => {
            let mut token = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut token) {
                return fail(e);
            }
            println!("{}", token_hash(token.trim()));
            ExitCode::SUCCESS
        }
        Some("serve") => {
            let Some(path) = args
                .iter()
                .position(|a| a == "--config")
                .and_then(|i| args.get(i + 1))
            else {
                return fail("--config is required");
            };
            let config: ApiConfig = match std::fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|t| toml::from_str(&t).map_err(|e| e.to_string()))
            {
                Ok(c) => c,
                Err(e) => return fail(e),
            };
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => return fail(e),
            };
            runtime.block_on(async move {
                let bus = match NatsBus::connect(&config.nats_url, 1_024).await {
                    Ok(b) => Arc::new(b),
                    Err(e) => return fail(e),
                };
                let state = match AppState::new(bus, &config) {
                    Ok(s) => s,
                    Err(e) => return fail(e),
                };
                if let Err(e) = listen_statuses(&state) {
                    return fail(e);
                }
                let listener = match tokio::net::TcpListener::bind(&config.listen).await {
                    Ok(l) => l,
                    Err(e) => return fail(e),
                };
                eprintln!("api listening on {}", config.listen);
                match axum::serve(listener, router(state)).await {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => fail(e),
                }
            })
        }
        _ => {
            eprintln!("usage: api serve --config <file> | api hash-token");
            ExitCode::from(2)
        }
    }
}
