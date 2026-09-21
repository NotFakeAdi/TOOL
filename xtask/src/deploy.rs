//! Deployment consistency, as build failures:
//!
//! - every metric the Prometheus rules and the Grafana dashboard name is one
//!   the code exports (a `tool_*` literal in shipping source, or a counter
//!   kind the metrics crate names);
//! - every Prometheus alert and every engine alert key has a section in
//!   `docs/runbook.md`.
//!
//! A rule over a metric nobody exports never fires, and an alert without a
//! runbook entry pages someone at 3am with nothing to act on; both are bugs.

use std::collections::BTreeSet;

fn is_ident(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'
}

/// Every `tool_*` identifier in `text`.
pub fn metric_names(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i + 5 <= bytes.len() {
        let starts = bytes[i..i + 5].iter().collect::<String>() == "tool_";
        let boundary = i == 0 || !(is_ident(bytes[i - 1]) || bytes[i - 1].is_ascii_uppercase());
        if starts && boundary {
            let mut j = i + 5;
            while j < bytes.len() && is_ident(bytes[j]) {
                j += 1;
            }
            if j > i + 5 {
                out.insert(bytes[i..j].iter().collect());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// Values of `kind="x"` and `kind=~"a|b"` selectors (JSON escapes removed).
pub fn kind_values(text: &str) -> BTreeSet<String> {
    let text = text.replace("\\\"", "\"");
    let mut out = BTreeSet::new();
    for (i, _) in text.match_indices("kind=") {
        let rest = &text[i + 5..];
        let rest = rest.strip_prefix('~').unwrap_or(rest);
        let Some(rest) = rest.strip_prefix('"') else {
            continue;
        };
        let Some(end) = rest.find('"') else { continue };
        for v in rest[..end].split('|') {
            if !v.is_empty() {
                out.insert(v.to_owned());
            }
        }
    }
    out
}

/// `- alert: Name` entries.
pub fn alert_names(rules: &str) -> Vec<String> {
    rules
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- alert:"))
        .map(|n| n.trim().to_owned())
        .collect()
}

/// Engine alert keys: `"key".into()` literals and `format!("prefix_{..}")`
/// prefixes in the alerts crate.
pub fn engine_alert_keys(alerts_src: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (i, _) in alerts_src.match_indices("\".into()") {
        let before = &alerts_src[..i];
        if let Some(start) = before.rfind('"') {
            let key = &before[start + 1..];
            if !key.is_empty() && key.chars().all(is_ident) {
                out.insert(key.to_owned());
            }
        }
    }
    for (i, _) in alerts_src.match_indices("format!(\"") {
        let rest = &alerts_src[i + 9..];
        if let Some(end) = rest.find("_{") {
            let prefix = &rest[..end];
            if !prefix.is_empty() && prefix.chars().all(is_ident) {
                out.insert(prefix.to_owned());
            }
        }
    }
    out
}

/// Counter kinds: `=> "name"` arms in the metrics crate.
pub fn counter_kinds(metrics_src: &str) -> BTreeSet<String> {
    metrics_src
        .match_indices("=> \"")
        .filter_map(|(i, _)| {
            let rest = &metrics_src[i + 4..];
            let end = rest.find('"')?;
            let name = &rest[..end];
            name.chars().all(is_ident).then(|| name.to_owned())
        })
        .collect()
}

/// `### Heading` texts.
pub fn runbook_sections(runbook: &str) -> BTreeSet<String> {
    runbook
        .lines()
        .filter_map(|l| l.strip_prefix("### "))
        .map(|h| h.trim().to_owned())
        .collect()
}

/// Inputs to the check.
pub struct Inputs<'a> {
    /// `deploy/prometheus/alerts.yml`.
    pub rules: &'a str,
    /// `deploy/grafana/*.json`, concatenated.
    pub dashboards: &'a str,
    /// `docs/runbook.md`.
    pub runbook: &'a str,
    /// Shipping Rust sources (`crates/*/src/**`).
    pub sources: &'a [(String, String)],
    /// `crates/alerts/src/lib.rs`.
    pub alerts_src: &'a str,
    /// `crates/metrics/src/lib.rs`.
    pub metrics_src: &'a str,
}

/// Every inconsistency found.
pub fn problems(i: &Inputs<'_>) -> Vec<String> {
    let exported: BTreeSet<String> = i
        .sources
        .iter()
        .flat_map(|(_, text)| metric_names(text))
        .collect();
    let kinds = counter_kinds(i.metrics_src);
    let mut out = Vec::new();
    for (what, text) in [("alerts.yml", i.rules), ("dashboard", i.dashboards)] {
        for name in metric_names(text) {
            if !exported.contains(&name) {
                out.push(format!(
                    "{what} names metric `{name}`, which no shipping code exports"
                ));
            }
        }
        for kind in kind_values(text) {
            if !kinds.contains(&kind) {
                out.push(format!(
                    "{what} selects kind=\"{kind}\", which is not a counter"
                ));
            }
        }
    }
    let sections = runbook_sections(i.runbook);
    for alert in alert_names(i.rules) {
        if !sections.contains(&alert) {
            out.push(format!(
                "Prometheus alert {alert} has no `### {alert}` runbook section"
            ));
        }
    }
    for key in engine_alert_keys(i.alerts_src) {
        if !sections.contains(&key) {
            out.push(format!(
                "engine alert `{key}` has no `### {key}` runbook section"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_names_are_whole_identifiers() {
        let names = metric_names("x tool_a_b{w=\"1\"} + rate(tool_c[5m]) mytool_d TOOL_e");
        assert_eq!(names, BTreeSet::from(["tool_a_b".into(), "tool_c".into()]));
    }

    #[test]
    fn kind_selectors_are_read_from_yaml_and_escaped_json() {
        let yaml = r#"increase(tool_events_total{kind="drift_halts"}[5m])"#;
        let json = r#"{"expr": "rate(tool_events_total{kind=~\"a|b\"}[5m])"}"#;
        assert_eq!(kind_values(yaml), BTreeSet::from(["drift_halts".into()]));
        assert_eq!(kind_values(json), BTreeSet::from(["a".into(), "b".into()]));
    }

    #[test]
    fn engine_keys_include_prefixes_of_formatted_keys() {
        let src = r#"add("stream_lag".into(), ..); add(format!("drift_wallet_{w}"), ..); "Not a key".into()"#;
        assert_eq!(
            engine_alert_keys(src),
            BTreeSet::from(["stream_lag".into(), "drift_wallet".into()])
        );
    }

    #[test]
    fn missing_exports_kinds_and_runbook_sections_are_reported() {
        let sources = vec![(
            "crates/x/src/lib.rs".to_string(),
            "gauge(\"tool_ok\", 1)".to_string(),
        )];
        let problems = problems(&Inputs {
            rules: "- alert: A\n  expr: tool_ok > 0 and tool_ghost > 0 and tool_events_total{kind=\"nope\"}",
            dashboards: "",
            runbook: "### B\n",
            sources: &sources,
            alerts_src: "add(\"journal\".into())",
            metrics_src: "Self::X => \"x\",",
        });
        assert_eq!(problems.len(), 5, "{problems:#?}");
        assert!(problems.iter().any(|p| p.contains("tool_ghost")));
        assert!(problems.iter().any(|p| p.contains("tool_events_total")));
        assert!(problems.iter().any(|p| p.contains("kind=\"nope\"")));
        assert!(problems.iter().any(|p| p.contains("alert A")));
        assert!(problems.iter().any(|p| p.contains("`journal`")));
    }
}
