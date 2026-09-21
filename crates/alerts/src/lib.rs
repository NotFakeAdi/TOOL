//! Operational alerts.
//!
//! Rules evaluate a [`Health`] snapshot the engine assembles each tick. An
//! alert fires on the transition into a condition and resolves on the
//! transition out, so a persisting condition is one alert, not one per tick.
//! Unknown inputs are conditions of their own ("stream lag not measured"),
//! never treated as healthy.
//!
//! Sinks: an in-memory log the API serves, and a JSON-lines writer (a file
//! the operator's log shipping picks up). Prometheus alert rules over the
//! same metrics live in `deploy/prometheus/alerts.yml`.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;

use tool_errors::Severity;
use tool_types::Slot;

/// Everything the rules look at. `None` means not measured.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Health {
    /// Slot of the snapshot.
    pub slot: Slot,
    /// Ingest lag, slots.
    pub stream_lag_slots: Option<u64>,
    /// Decode failures per 10 000 decoded transactions over the last window.
    pub decode_failure_bps: Option<u32>,
    /// Ledger/chain drift per wallet, largest absolute lamports (or base
    /// units) of any asset.
    pub drift: Vec<(u32, u128)>,
    /// Reservations older than the stuck threshold.
    pub stuck_reservations: u32,
    /// Realized loss today, lamports.
    pub daily_loss: u64,
    /// Daily loss stop, lamports.
    pub daily_loss_stop: u64,
    /// Wallet balances below their floor: (wallet, balance, floor).
    pub below_floor: Vec<(u32, u64, u64)>,
    /// Disk used on the data volume, bps.
    pub disk_used_bps: Option<u16>,
    /// Global kill switch engaged.
    pub kill_switch: bool,
    /// Landed share of terminal attempts over the recent window, bps, with
    /// the attempt count.
    pub land_rate: Option<(u16, u32)>,
    /// RPC/Jito transport errors in the recent window.
    pub transport_errors: u32,
    /// Journal writable.
    pub journal_ok: bool,
}

/// Thresholds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thresholds {
    /// Lag that alerts.
    pub stream_lag_slots: u64,
    /// Decode failure rate that alerts.
    pub decode_failure_bps: u32,
    /// Daily loss share of the stop that warns, bps.
    pub daily_loss_warn_bps: u16,
    /// Disk use that alerts, bps.
    pub disk_bps: u16,
    /// Land rate below this alerts, with at least `min_attempts`.
    pub land_rate_bps: u16,
    /// Attempts needed before land rate means anything.
    pub min_attempts: u32,
    /// Transport errors that alert.
    pub transport_errors: u32,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            stream_lag_slots: 10,
            decode_failure_bps: 50,
            daily_loss_warn_bps: 8_000,
            disk_bps: 8_500,
            land_rate_bps: 5_000,
            min_attempts: 20,
            transport_errors: 20,
        }
    }
}

/// An alert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    /// Stable key.
    pub key: String,
    /// Severity.
    pub severity: Severity,
    /// What is wrong, with the numbers.
    pub summary: String,
    /// Slot it changed state.
    pub slot: Slot,
    /// Firing (`true`) or resolved.
    pub firing: bool,
}

fn conditions(h: &Health, t: &Thresholds) -> BTreeMap<String, (Severity, String)> {
    let mut c = BTreeMap::new();
    let mut add = |k: String, s: Severity, m: String| {
        c.insert(k, (s, m));
    };
    match h.stream_lag_slots {
        None => add(
            "stream_lag_unmeasured".into(),
            Severity::Degraded,
            "stream lag is not measured".into(),
        ),
        Some(l) if l > t.stream_lag_slots => {
            add(
                "stream_lag".into(),
                Severity::Degraded,
                format!("ingest is {l} slots behind"),
            );
        }
        _ => {}
    }
    if let Some(r) = h.decode_failure_bps
        && r > t.decode_failure_bps
    {
        add(
            "decode_failures".into(),
            Severity::Degraded,
            format!("decode failures at {r} bps"),
        );
    }
    for (w, d) in &h.drift {
        if *d > 0 {
            add(
                format!("drift_wallet_{w}"),
                Severity::Critical,
                format!("wallet {w} ledger drift {d}; trading halted"),
            );
        }
    }
    if h.stuck_reservations > 0 {
        add(
            "stuck_reservations".into(),
            Severity::Degraded,
            format!("{} reservations stuck", h.stuck_reservations),
        );
    }
    if h.daily_loss_stop > 0 {
        let used = u128::from(h.daily_loss) * 10_000 / u128::from(h.daily_loss_stop);
        if used >= 10_000 {
            add(
                "daily_loss_stop".into(),
                Severity::Critical,
                format!("daily loss {} reached the stop", h.daily_loss),
            );
        } else if used >= u128::from(t.daily_loss_warn_bps) {
            add(
                "daily_loss_near".into(),
                Severity::Degraded,
                format!("daily loss at {used} bps of the stop"),
            );
        }
    }
    for (w, b, f) in &h.below_floor {
        add(
            format!("balance_floor_wallet_{w}"),
            Severity::Degraded,
            format!("wallet {w} balance {b} below floor {f}"),
        );
    }
    match h.disk_used_bps {
        None => add(
            "disk_unmeasured".into(),
            Severity::Degraded,
            "disk use is not measured".into(),
        ),
        Some(d) if d >= t.disk_bps => add(
            "disk".into(),
            Severity::Critical,
            format!("disk {d} bps used"),
        ),
        _ => {}
    }
    if h.kill_switch {
        add(
            "kill_switch".into(),
            Severity::Critical,
            "global kill switch engaged".into(),
        );
    }
    if let Some((rate, n)) = h.land_rate
        && n >= t.min_attempts
        && rate < t.land_rate_bps
    {
        add(
            "execution_degraded".into(),
            Severity::Degraded,
            format!("land rate {rate} bps over {n} attempts"),
        );
    }
    if h.transport_errors >= t.transport_errors {
        add(
            "transport_errors".into(),
            Severity::Degraded,
            format!("{} RPC/Jito errors in window", h.transport_errors),
        );
    }
    if !h.journal_ok {
        add(
            "journal".into(),
            Severity::Critical,
            "journal not writable; signing stopped".into(),
        );
    }
    c
}

/// A destination for alert transitions.
pub trait AlertSink {
    /// Deliver.
    ///
    /// # Errors
    /// The delivery failure; the evaluator keeps the alert for retry.
    fn send(&mut self, alert: &Alert) -> std::io::Result<()>;
}

/// Writes one JSON object per line.
pub struct JsonLines<W: Write> {
    out: W,
}

impl<W: Write> JsonLines<W> {
    /// A sink over a writer.
    pub const fn new(out: W) -> Self {
        Self { out }
    }

    /// The writer.
    pub fn into_inner(self) -> W {
        self.out
    }
}

fn escape(s: &str) -> String {
    s.chars()
        .flat_map(|c| match c {
            '"' => vec!['\\', '"'],
            '\\' => vec!['\\', '\\'],
            '\n' => vec!['\\', 'n'],
            c if (c as u32) < 0x20 => format!("\\u{:04x}", c as u32).chars().collect(),
            c => vec![c],
        })
        .collect()
}

impl<W: Write> AlertSink for JsonLines<W> {
    fn send(&mut self, a: &Alert) -> std::io::Result<()> {
        writeln!(
            self.out,
            "{{\"key\":\"{}\",\"severity\":\"{:?}\",\"summary\":\"{}\",\"slot\":{},\"firing\":{}}}",
            escape(&a.key),
            a.severity,
            escape(&a.summary),
            a.slot.0,
            a.firing
        )?;
        self.out.flush()
    }
}

/// Evaluates rules and tracks what is firing.
pub struct Alerts {
    thresholds: Thresholds,
    firing: BTreeMap<String, Alert>,
    history: VecDeque<Alert>,
    undelivered: Vec<Alert>,
}

impl Alerts {
    /// An evaluator.
    #[must_use]
    pub const fn new(thresholds: Thresholds) -> Self {
        Self {
            thresholds,
            firing: BTreeMap::new(),
            history: VecDeque::new(),
            undelivered: Vec::new(),
        }
    }

    /// Evaluate a snapshot; returns the transitions and sends them.
    pub fn evaluate(&mut self, health: &Health, sink: &mut dyn AlertSink) -> Vec<Alert> {
        let now = conditions(health, &self.thresholds);
        let mut changes = Vec::new();
        for (key, (severity, summary)) in &now {
            let changed = self.firing.get(key).is_none_or(|a| a.severity != *severity);
            if changed {
                let a = Alert {
                    key: key.clone(),
                    severity: *severity,
                    summary: summary.clone(),
                    slot: health.slot,
                    firing: true,
                };
                self.firing.insert(key.clone(), a.clone());
                changes.push(a);
            }
        }
        let resolved: Vec<String> = self
            .firing
            .keys()
            .filter(|k| !now.contains_key(*k))
            .cloned()
            .collect();
        for key in resolved {
            if let Some(mut a) = self.firing.remove(&key) {
                a.firing = false;
                a.slot = health.slot;
                changes.push(a);
            }
        }
        let mut pending = std::mem::take(&mut self.undelivered);
        pending.extend(changes.iter().cloned());
        for a in pending {
            if sink.send(&a).is_err() {
                self.undelivered.push(a);
            }
        }
        for a in &changes {
            if self.history.len() == 1_000 {
                self.history.pop_front();
            }
            self.history.push_back(a.clone());
        }
        changes
    }

    /// Currently firing.
    pub fn firing(&self) -> impl Iterator<Item = &Alert> {
        self.firing.values()
    }

    /// Recent transitions.
    pub fn history(&self) -> impl Iterator<Item = &Alert> {
        self.history.iter()
    }

    /// Transitions not yet delivered.
    #[must_use]
    pub fn undelivered(&self) -> usize {
        self.undelivered.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy() -> Health {
        Health {
            slot: Slot(1),
            stream_lag_slots: Some(1),
            decode_failure_bps: Some(0),
            daily_loss_stop: 100,
            disk_used_bps: Some(1_000),
            land_rate: Some((9_000, 100)),
            journal_ok: true,
            ..Health::default()
        }
    }

    #[test]
    fn a_condition_fires_once_and_resolves_once() {
        let mut alerts = Alerts::new(Thresholds::default());
        let mut sink = JsonLines::new(Vec::new());
        assert!(alerts.evaluate(&healthy(), &mut sink).is_empty());
        let mut h = healthy();
        h.stream_lag_slots = Some(50);
        h.drift = vec![(3, 7)];
        assert_eq!(alerts.evaluate(&h, &mut sink).len(), 2);
        assert!(
            alerts.evaluate(&h, &mut sink).is_empty(),
            "persisting is not new"
        );
        let resolved = alerts.evaluate(&healthy(), &mut sink);
        assert_eq!(resolved.len(), 2);
        assert!(resolved.iter().all(|a| !a.firing));
        let text = String::from_utf8(sink.into_inner()).unwrap();
        assert_eq!(text.lines().count(), 4);
        assert!(text.contains("\"key\":\"drift_wallet_3\",\"severity\":\"Critical\""));
    }

    #[test]
    fn unmeasured_inputs_alert_and_thresholds_apply() {
        let mut alerts = Alerts::new(Thresholds::default());
        let mut sink = JsonLines::new(Vec::new());
        let h = Health {
            slot: Slot(2),
            daily_loss: 85,
            daily_loss_stop: 100,
            land_rate: Some((1_000, 5)),
            below_floor: vec![(1, 10, 50)],
            kill_switch: true,
            ..Health::default()
        };
        let keys: Vec<String> = alerts
            .evaluate(&h, &mut sink)
            .into_iter()
            .map(|a| a.key)
            .collect();
        assert_eq!(
            keys,
            vec![
                "balance_floor_wallet_1",
                "daily_loss_near",
                "disk_unmeasured",
                "journal",
                "kill_switch",
                "stream_lag_unmeasured"
            ],
            "land rate over 5 attempts is not yet evidence"
        );
    }

    #[test]
    fn stream_lag_decode_failures_drift_and_daily_loss_approach_each_fire() {
        let mut alerts = Alerts::new(Thresholds::default());
        let mut sink = JsonLines::new(Vec::new());
        assert!(alerts.evaluate(&healthy(), &mut sink).is_empty());
        let t = Thresholds::default();
        let mut h = healthy();
        h.stream_lag_slots = Some(t.stream_lag_slots + 1);
        h.decode_failure_bps = Some(t.decode_failure_bps + 1);
        h.drift = vec![(2, 1)];
        h.daily_loss_stop = 10_000;
        h.daily_loss = 10_000 * u64::from(t.daily_loss_warn_bps) / 10_000;
        let mut keys: Vec<String> = alerts
            .evaluate(&h, &mut sink)
            .into_iter()
            .filter(|a| a.firing)
            .map(|a| a.key)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "daily_loss_near",
                "decode_failures",
                "drift_wallet_2",
                "stream_lag"
            ]
        );
    }
    #[test]
    fn failed_delivery_is_retried() {
        struct Down(bool);
        impl AlertSink for Down {
            fn send(&mut self, _: &Alert) -> std::io::Result<()> {
                if self.0 {
                    Err(std::io::Error::other("down"))
                } else {
                    Ok(())
                }
            }
        }
        let mut alerts = Alerts::new(Thresholds::default());
        let mut h = healthy();
        h.kill_switch = true;
        alerts.evaluate(&h, &mut Down(true));
        assert_eq!(alerts.undelivered(), 1);
        alerts.evaluate(&h, &mut Down(false));
        assert_eq!(alerts.undelivered(), 0);
    }
}
