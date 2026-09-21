//! Preflight: checks a production environment before the engine runs,
//! without printing a secret.
//!
//! `engine preflight` runs every check and prints PASS / WARN / FAIL lines;
//! engine startup runs the local ones ([`startup`]) and refuses on a FAIL.
//! Details name settings, variables, paths and counts, never a token, a
//! passphrase or a provider URL (URLs can carry API keys).

use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tool_config::{BusSection, Config, SourceSection};
use tool_rpc::{HttpTransport, SolanaRpc};
use tool_types::Mode;

use crate::gate::MAINNET_GENESIS;
use crate::run::{endpoint, provider_summary, token};

/// Outcome of one check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Fine.
    Pass,
    /// Worth a look; does not stop startup.
    Warn,
    /// Stops startup.
    Fail,
}

/// One check's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    /// What was checked.
    pub name: &'static str,
    /// Outcome.
    pub level: Level,
    /// Why, with no secret in it.
    pub detail: String,
}

impl Check {
    fn new(name: &'static str, level: Level, detail: impl Into<String>) -> Self {
        Self {
            name,
            level,
            detail: detail.into(),
        }
    }
}

/// Whether any check failed.
#[must_use]
pub fn failed(checks: &[Check]) -> bool {
    checks.iter().any(|c| c.level == Level::Fail)
}

/// Render checks for a terminal.
#[must_use]
pub fn render(checks: &[Check]) -> String {
    checks
        .iter()
        .map(|c| {
            let tag = match c.level {
                Level::Pass => "PASS",
                Level::Warn => "WARN",
                Level::Fail => "FAIL",
            };
            format!("{tag}  {:<12} {}", c.name, c.detail)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every check: the local ones, then (with `network`) the cluster identity
/// and reachability of the block engine, the stream endpoint and NATS.
#[must_use]
pub fn run(config: &Config, network: bool) -> Vec<Check> {
    let mut out = startup(config, false);
    if network {
        out.extend(remote(config));
    } else {
        out.push(Check::new(
            "network",
            Level::Warn,
            "skipped (--offline): cluster identity and endpoints not checked",
        ));
    }
    out
}

/// The checks engine startup refuses on: configuration, funded-mainnet
/// safety, provider settings, directories and keystores, free disk. An
/// `offline` run (paper replay, backtest) uses no provider and no source
/// from the configuration, so those are not checked.
#[must_use]
pub fn startup(config: &Config, offline: bool) -> Vec<Check> {
    let mut out = vec![configuration(config)];
    out.extend(live_safety(config));
    if !offline {
        out.extend(providers(config));
    }
    out.extend(directories(config, offline));
    out.push(disk(config));
    out
}

fn configuration(config: &Config) -> Check {
    match crate::assemble::plan(config) {
        Ok(plan) => Check::new(
            "config",
            Level::Pass,
            format!(
                "{} strategies, {} wallets",
                plan.strategies.len(),
                plan.wallets.len()
            ),
        ),
        Err(e) => Check::new("config", Level::Fail, e.to_string()),
    }
}

/// Funded mainnet execution needs a `mainnet-live` build as well as
/// `allow_live_trading`, a live strategy and an arm file. A configuration
/// that asks for it from a build that cannot do it is refused rather than
/// left to fail trade by trade.
fn live_safety(config: &Config) -> Vec<Check> {
    let mainnet = config.cluster.expected_genesis == MAINNET_GENESIS;
    let live_build = cfg!(feature = "mainnet-live");
    let live_strategies: Vec<&str> = config
        .strategies
        .iter()
        .filter(|s| Mode::from(s.mode) == Mode::Live)
        .map(|s| s.id.as_str())
        .collect();
    let mut out = Vec::new();
    if mainnet && !live_build && config.allow_live_trading {
        out.push(Check::new(
            "live-safety",
            Level::Fail,
            "allow_live_trading = true on mainnet, which this build cannot execute \
             (no mainnet-live feature): set it to false for paper or simulate",
        ));
    }
    if mainnet && !live_build && !live_strategies.is_empty() {
        out.push(Check::new(
            "live-safety",
            Level::Fail,
            format!(
                "strategies {live_strategies:?} are live on mainnet, which this build cannot execute"
            ),
        ));
    }
    if config.allow_live_trading && live_strategies.is_empty() {
        out.push(Check::new(
            "live-safety",
            Level::Warn,
            "allow_live_trading = true but no strategy is live",
        ));
    }
    if out.iter().all(|c| c.level != Level::Fail) {
        out.push(Check::new(
            "live-safety",
            Level::Pass,
            format!(
                "funded mainnet execution {}; allow_live_trading = {}; live strategies: {}",
                if live_build {
                    "compiled in (mainnet-live)"
                } else {
                    "impossible in this build"
                },
                config.allow_live_trading,
                live_strategies.len()
            ),
        ));
    }
    out
}

/// `true` when a literal URL looks like it carries a credential: userinfo,
/// or a query string (providers put keys in both).
fn carries_credential(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    authority.contains('@') || url.contains('?')
}

fn providers(config: &Config) -> Vec<Check> {
    let mut out = Vec::new();
    match provider_summary(config) {
        Ok(lines) => {
            for line in lines {
                out.push(Check::new("providers", Level::Pass, line));
            }
        }
        Err(e) => out.push(Check::new("providers", Level::Fail, e.to_string())),
    }
    let mut literal = vec![("cluster.rpc_url", config.cluster.rpc_url.as_str())];
    if let Some(j) = &config.cluster.jito_url {
        literal.push(("cluster.jito_url", j.as_str()));
    }
    if let SourceSection::Yellowstone { endpoint: e, .. } = &config.source {
        literal.push(("source.endpoint", e.as_str()));
    }
    for (field, value) in literal {
        if !value.starts_with("env:") && carries_credential(value) {
            out.push(Check::new(
                "providers",
                Level::Fail,
                format!(
                    "{field} is a literal URL with userinfo or a query string, which is where \
                     providers put keys: move it to engine.env and write env:NAME"
                ),
            ));
        }
    }
    let signing = config
        .strategies
        .iter()
        .any(|s| Mode::from(s.mode) == Mode::Live);
    if signing {
        let name = &config.engine.keystore_passphrase_env;
        out.push(match token("engine.keystore_passphrase_env", Some(name)) {
            Ok(_) => Check::new(
                "providers",
                Level::Pass,
                format!("keystore passphrase: environment variable {name} (set)"),
            ),
            Err(e) => Check::new("providers", Level::Fail, e.to_string()),
        });
    }
    out
}

#[cfg(unix)]
fn mode_of(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn mode_of(_: &Path) -> Option<u32> {
    None
}

fn directories(config: &Config, offline: bool) -> Vec<Check> {
    let mut out = Vec::new();
    let data = Path::new(&config.engine.data_dir);
    if data.is_dir() {
        let probe = data.join(".preflight-probe");
        let writable = std::fs::write(&probe, b"").is_ok();
        let _ = std::fs::remove_file(&probe);
        out.push(match (writable, mode_of(data)) {
            (false, _) => Check::new(
                "directories",
                Level::Fail,
                format!("data_dir {} is not writable by this user", data.display()),
            ),
            (true, Some(m)) if m & 0o077 != 0 => Check::new(
                "directories",
                Level::Warn,
                format!(
                    "data_dir {} is mode {m:o}; the journal, ledger and leases belong to the engine alone (0700)",
                    data.display()
                ),
            ),
            (true, _) => Check::new(
                "directories",
                Level::Pass,
                format!("data_dir {} writable", data.display()),
            ),
        });
    } else {
        out.push(Check::new(
            "directories",
            Level::Fail,
            format!(
                "data_dir {} does not exist (deploy/scripts/install.sh creates it)",
                data.display()
            ),
        ));
    }
    // Keystores are opened only for wallets that sign.
    let signing = config
        .strategies
        .iter()
        .any(|s| Mode::from(s.mode) == Mode::Live);
    for w in &config.wallets {
        if !(signing && Mode::from(w.max_mode) == Mode::Live) {
            continue;
        }
        let store = Path::new(&w.key.store_path);
        out.push(match mode_of(store) {
            _ if !store.is_file() => Check::new(
                "directories",
                Level::Fail,
                format!("wallet {} keystore {} does not exist", w.id, store.display()),
            ),
            Some(m) if m & 0o077 != 0 => Check::new(
                "directories",
                Level::Fail,
                format!(
                    "wallet {} keystore {} is mode {m:o}: it must be readable by the engine user only (0600)",
                    w.id,
                    store.display()
                ),
            ),
            _ => Check::new(
                "directories",
                Level::Pass,
                format!("wallet {} keystore present, owner-only", w.id),
            ),
        });
    }
    if let SourceSection::Replay { path } = &config.source
        && !offline
        && !Path::new(path).is_file()
    {
        out.push(Check::new(
            "directories",
            Level::Fail,
            format!("replay recording {path} does not exist"),
        ));
    }
    out
}

fn disk(config: &Config) -> Check {
    let floor = config.engine.min_free_disk_bytes;
    let dir = Path::new(&config.engine.data_dir);
    let target = if dir.exists() {
        dir
    } else {
        dir.parent().unwrap_or(dir)
    };
    let gib = |b: u64| b as f64 / f64::from(1u32 << 30);
    match tool_storage_guard::disk_space(target) {
        Ok(d) if d.available >= floor => Check::new(
            "disk",
            Level::Pass,
            format!(
                "{:.1} GiB free where the data lives (floor {:.1} GiB)",
                gib(d.available),
                gib(floor)
            ),
        ),
        Ok(d) => Check::new(
            "disk",
            Level::Fail,
            format!(
                "{:.1} GiB free where the data lives, below the floor of {:.1} GiB (engine.min_free_disk_bytes)",
                gib(d.available),
                gib(floor)
            ),
        ),
        Err(e) => Check::new(
            "disk",
            Level::Fail,
            format!("free space not measurable: {e}"),
        ),
    }
}

/// `host:port` of a URL, with `default` when the port is implicit.
fn host_port(url: &str, default: u16) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?']).next()?;
    let authority = authority.rsplit('@').next()?;
    if authority.is_empty() {
        return None;
    }
    Some(if authority.contains(':') {
        authority.to_owned()
    } else {
        format!("{authority}:{default}")
    })
}

fn reachable(name: &'static str, what: &str, url: &str, default: u16) -> Check {
    let Some(addr) = host_port(url, default) else {
        return Check::new(name, Level::Fail, format!("{what}: not a URL"));
    };
    let connected = addr
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .is_some_and(|a| TcpStream::connect_timeout(&a, Duration::from_secs(5)).is_ok());
    // The host and port are not secret; the path and query may be.
    if connected {
        Check::new(name, Level::Pass, format!("{what} reachable at {addr}"))
    } else {
        Check::new(name, Level::Fail, format!("{what} not reachable at {addr}"))
    }
}

fn remote(config: &Config) -> Vec<Check> {
    let mut out = Vec::new();
    match endpoint("cluster.rpc_url", &config.cluster.rpc_url) {
        Ok(url) => {
            let rpc = SolanaRpc::new(Arc::new(HttpTransport::new(Duration::from_secs(10))), url);
            out.push(match rpc.genesis_hash() {
                Ok(g) if g == config.cluster.expected_genesis => Check::new(
                    "cluster",
                    Level::Pass,
                    format!("endpoint reports the expected genesis {g}"),
                ),
                Ok(g) => Check::new(
                    "cluster",
                    Level::Fail,
                    format!(
                        "endpoint reports genesis {g}, expected {}",
                        config.cluster.expected_genesis
                    ),
                ),
                Err(e) => Check::new("cluster", Level::Fail, format!("RPC: {e}")),
            });
        }
        Err(e) => out.push(Check::new("cluster", Level::Fail, e.to_string())),
    }
    if let Some(value) = &config.cluster.jito_url {
        match endpoint("cluster.jito_url", value) {
            Ok(url) => {
                let jito = tool_rpc::JitoClient::new(
                    Arc::new(HttpTransport::new(Duration::from_secs(10))),
                    &url,
                    format!("{url}/api/v1/bundles/tip_floor"),
                );
                out.push(match jito.tip_accounts() {
                    Ok(a) if !a.is_empty() => Check::new(
                        "jito",
                        Level::Pass,
                        format!("block engine serves {} tip accounts", a.len()),
                    ),
                    Ok(_) => Check::new("jito", Level::Fail, "block engine lists no tip accounts"),
                    Err(e) => Check::new("jito", Level::Fail, format!("block engine: {e}")),
                });
            }
            Err(e) => out.push(Check::new("jito", Level::Fail, e.to_string())),
        }
    }
    if let SourceSection::Yellowstone { endpoint: e, .. } = &config.source {
        match endpoint("source.endpoint", e) {
            Ok(url) => out.push(reachable("yellowstone", "stream endpoint", &url, 443)),
            Err(err) => out.push(Check::new("yellowstone", Level::Fail, err.to_string())),
        }
    }
    match &config.bus {
        BusSection::Nats { url } => out.push(reachable("nats", "NATS", url, 4222)),
        BusSection::None => out.push(Check::new(
            "nats",
            Level::Pass,
            "no bus configured (single process; the API cannot reach this engine)",
        )),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_in_literal_urls_are_recognised() {
        assert!(carries_credential("https://rpc.example/?api-key=abc"));
        assert!(carries_credential("https://user:pw@rpc.example/"));
        assert!(!carries_credential("https://api.mainnet-beta.solana.com"));
        assert!(!carries_credential("https://mainnet.block-engine.jito.wtf"));
    }

    #[test]
    fn host_and_port_come_from_the_authority_only() {
        assert_eq!(
            host_port("https://h.example/?api-key=x", 443).as_deref(),
            Some("h.example:443")
        );
        assert_eq!(
            host_port("nats://127.0.0.1:4222", 4222).as_deref(),
            Some("127.0.0.1:4222")
        );
        assert_eq!(
            host_port("https://u:secret@h.example:2053/p", 443).as_deref(),
            Some("h.example:2053"),
            "userinfo never reaches a detail"
        );
    }
}
