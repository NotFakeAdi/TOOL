//! Region measurement: TCP handshake round-trip time from this host to every
//! Jito block-engine region and to any extra endpoints named on the command
//! line (the RPC and gRPC providers).
//!
//! A TCP connect completes in one round trip, so the handshake time is the
//! network RTT plus the peer's accept latency — the number that decides which
//! region and provider to co-locate with. It measures *this* host: run it on
//! the production host before choosing a region. Nothing is sent after the
//! handshake.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// Block-engine regions (docs/03-providers-and-infra.md §1, verified against
/// the Jito documentation). Devnet has no block engine.
pub const JITO_MAINNET: [(&str, &str); 9] = [
    ("global", "mainnet.block-engine.jito.wtf"),
    ("amsterdam", "amsterdam.mainnet.block-engine.jito.wtf"),
    ("dublin", "dublin.mainnet.block-engine.jito.wtf"),
    ("frankfurt", "frankfurt.mainnet.block-engine.jito.wtf"),
    ("london", "london.mainnet.block-engine.jito.wtf"),
    ("ny", "ny.mainnet.block-engine.jito.wtf"),
    ("slc", "slc.mainnet.block-engine.jito.wtf"),
    ("singapore", "singapore.mainnet.block-engine.jito.wtf"),
    ("tokyo", "tokyo.mainnet.block-engine.jito.wtf"),
];

/// Testnet regions.
pub const JITO_TESTNET: [(&str, &str); 3] = [
    ("testnet global", "testnet.block-engine.jito.wtf"),
    ("testnet dallas", "dallas.testnet.block-engine.jito.wtf"),
    ("testnet ny", "ny.testnet.block-engine.jito.wtf"),
];

/// One endpoint's result.
#[derive(Clone, Debug)]
pub struct Measurement {
    /// Label.
    pub label: String,
    /// Host.
    pub host: String,
    /// Address connected to.
    pub addr: Option<SocketAddr>,
    /// Successful handshake times.
    pub samples: Vec<Duration>,
    /// Failures.
    pub errors: Vec<String>,
}

impl Measurement {
    /// Minimum RTT.
    #[must_use]
    pub fn min(&self) -> Option<Duration> {
        self.samples.iter().min().copied()
    }

    /// Median RTT.
    #[must_use]
    pub fn median(&self) -> Option<Duration> {
        let mut s = self.samples.clone();
        s.sort_unstable();
        s.get(s.len() / 2).copied()
    }
}

/// Measure one host `samples` times.
#[must_use]
pub fn measure(
    label: &str,
    host: &str,
    port: u16,
    samples: usize,
    timeout: Duration,
) -> Measurement {
    let mut m = Measurement {
        label: label.to_owned(),
        host: host.to_owned(),
        addr: None,
        samples: Vec::new(),
        errors: Vec::new(),
    };
    let addr = match (host, port).to_socket_addrs().map(|mut a| a.next()) {
        Ok(Some(a)) => a,
        Ok(None) => {
            m.errors.push("no address".into());
            return m;
        }
        Err(e) => {
            m.errors.push(format!("resolve: {e}"));
            return m;
        }
    };
    m.addr = Some(addr);
    for _ in 0..samples {
        let start = Instant::now();
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                m.samples.push(start.elapsed());
                drop(stream);
            }
            Err(e) => m.errors.push(e.to_string()),
        }
    }
    m
}

fn ms(d: Option<Duration>) -> String {
    d.map_or_else(
        || "-".into(),
        |d| format!("{:.1}", d.as_secs_f64() * 1_000.0),
    )
}

/// A markdown table, best region first.
#[must_use]
pub fn table(mut results: Vec<Measurement>) -> String {
    results.sort_by_key(|m| m.min().unwrap_or(Duration::MAX));
    let mut out = String::from(
        "| endpoint | host | address | min ms | median ms | ok/total |\n|---|---|---|---|---|---|\n",
    );
    for m in &results {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {}/{} |\n",
            m.label,
            m.host,
            m.addr.map_or_else(|| "-".into(), |a| a.ip().to_string()),
            ms(m.min()),
            ms(m.median()),
            m.samples.len(),
            m.samples.len() + m.errors.len()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_and_ordering_do_not_need_a_network() {
        let a = Measurement {
            label: "a".into(),
            host: "a".into(),
            addr: None,
            samples: vec![
                Duration::from_millis(30),
                Duration::from_millis(10),
                Duration::from_millis(20),
            ],
            errors: vec![],
        };
        let b = Measurement {
            label: "b".into(),
            host: "b".into(),
            addr: None,
            samples: vec![],
            errors: vec!["timeout".into()],
        };
        assert_eq!(a.min(), Some(Duration::from_millis(10)));
        assert_eq!(a.median(), Some(Duration::from_millis(20)));
        let t = table(vec![b, a]);
        let a_row = t.find("| a |").unwrap();
        let b_row = t.find("| b |").unwrap();
        assert!(a_row < b_row, "reachable regions sort first:\n{t}");
        assert!(t.contains("| 0/1 |"));
    }
}
