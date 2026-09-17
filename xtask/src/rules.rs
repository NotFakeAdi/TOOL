//! The architectural rules, expressed as data over a dependency graph.
//!
//! Kept pure so the checker itself can be tested without invoking cargo
//! (Phase 0 acceptance criterion 2).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;

/// How one crate depends on another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DepKind {
    /// A normal (shipping) dependency.
    Normal,
    /// A dev-dependency: tests and benches only.
    Dev,
    /// A build-dependency.
    Build,
}

/// One edge of the workspace-internal dependency graph.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Edge {
    /// Depending crate.
    pub from: String,
    /// Depended-upon crate.
    pub to: String,
    /// Dependency kind.
    pub kind: DepKind,
}

impl Edge {
    /// Convenience constructor.
    #[must_use]
    pub fn new(from: &str, to: &str, kind: DepKind) -> Self {
        Self {
            from: from.to_owned(),
            to: to.to_owned(),
            kind,
        }
    }
}

/// A forbidden-dependency rule.
#[derive(Clone, Debug)]
pub struct Rule {
    /// Crates the rule applies to.
    pub from: &'static [&'static str],
    /// Crates they may not reach.
    pub forbidden: &'static [&'static str],
    /// Whether reaching it indirectly also counts.
    pub transitive: bool,
    /// Why this rule exists, quoted in the failure message.
    pub because: &'static str,
}

/// A rule that was broken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    /// The offending crate.
    pub from: String,
    /// What it reached.
    pub to: String,
    /// The path it took (length 2 for a direct edge).
    pub path: Vec<String>,
    /// The rule's rationale.
    pub because: &'static str,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} must not depend on {} (via {}) - {}",
            self.from,
            self.to,
            self.path.join(" -> "),
            self.because
        )
    }
}

/// The rules this workspace is held to.
///
/// Each one exists because of a specific failure it prevents, named in
/// `because` so a failure message explains itself.
pub const RULES: &[Rule] = &[
    Rule {
        from: &["tool-strategy"],
        forbidden: &[
            "tool-signer",
            "tool-execution",
            "tool-txfmt",
            "tool-fees",
            "tool-bus",
            "tool-rpc",
            "tool-journal",
            "tool-engine",
            "tool-ledger",
        ],
        transitive: true,
        because: "strategies emit intents only; they must not reach keys, submission, fees or transport",
    },
    Rule {
        from: &["tool-signer"],
        forbidden: &[
            "tool-strategy",
            "tool-execution",
            "tool-ingest",
            "tool-bus",
            "tool-config",
            "tool-fees",
        ],
        transitive: true,
        because: "the signer is the smallest possible audit surface",
    },
    Rule {
        from: &[
            "tool-token-intel",
            "tool-wallet-graph",
            "tool-scanner",
            "tool-opportunity",
            "tool-backtest",
            "tool-alerts",
            "tool-exec-analytics",
            "tool-market",
        ],
        forbidden: &[
            "tool-signer",
            "tool-execution",
            "tool-txfmt",
            "tool-fees",
            "tool-bus",
            "tool-rpc",
            "tool-journal",
            "tool-engine",
        ],
        transitive: true,
        because: "reserved modules share the strategy boundary: no keys, no submission, no fee formats",
    },
    Rule {
        from: &["tool-api", "tool-protocol"],
        forbidden: &[
            "tool-signer",
            "tool-execution",
            "tool-engine",
            "tool-rpc",
            "tool-journal",
            "tool-txfmt",
            "tool-fees",
            "tool-adapters",
            "tool-market",
            "tool-ledger",
            "tool-risk",
            "tool-strategy",
            "tool-ingest",
        ],
        transitive: true,
        because: "the operator API reads status and sends bounded commands; it must hold no keys, no execution clients and no trading state",
    },
    Rule {
        from: &["tool-risk"],
        forbidden: &[
            "tool-txfmt",
            "tool-execution",
            "tool-signer",
            "tool-strategy",
        ],
        transitive: true,
        because: "risk limits are lamport-denominated and format-independent (ADR-027)",
    },
    Rule {
        from: &["tool-types", "tool-errors"],
        forbidden: &[
            "tool-config",
            "tool-bus",
            "tool-fees",
            "tool-txfmt",
            "tool-execution",
            "tool-ingest",
            "tool-strategy",
            "tool-risk",
            "tool-signer",
            "tool-testkit",
            "tool-chain-state",
            "tool-blockhash",
            "tool-metrics",
        ],
        transitive: true,
        because: "the foundation crates must have no workspace dependencies",
    },
    Rule {
        from: &[
            "tool-ingest",
            "tool-fees",
            "tool-execution",
            "tool-config",
            "tool-bus",
            "tool-chain-state",
            "tool-blockhash",
            "tool-metrics",
        ],
        forbidden: &["tool-strategy", "tool-signer"],
        transitive: true,
        because: "infrastructure must not depend on the policy layers above it",
    },
    Rule {
        from: &["tool-adapters", "tool-chain-tx", "tool-token-safety"],
        forbidden: &[
            "tool-signer",
            "tool-execution",
            "tool-strategy",
            "tool-risk",
            "tool-bus",
            "tool-ingest",
            "tool-fixture-recorder",
        ],
        transitive: true,
        because: "protocol adapters decode, quote and build unsigned instructions from data handed to them; they must not reach keys, submission, policy, transport or the network",
    },
    Rule {
        from: &["tool-chain-tx", "tool-token-safety"],
        forbidden: &["tool-adapters"],
        transitive: true,
        because: "the normalized transaction and token-safety layers sit below the protocol adapters (raw chain data -> normalized transaction -> adapter)",
    },
    Rule {
        from: &["tool-chain-state", "tool-blockhash"],
        forbidden: &["tool-ingest", "tool-txfmt", "tool-fees", "tool-execution"],
        transitive: true,
        because: "state and blockhash tracking are fed by the engine; they must not reach back into transport or execution",
    },
];

/// Crates that may never appear as a normal (non-dev) dependency.
pub const TEST_ONLY_CRATES: &[&str] = &[
    "tool-testkit",
    "tool-txfmt-fixture",
    "tool-fixture-recorder",
    "tool-adapter-conformance",
];

/// Find every rule violation in `edges`.
#[must_use]
pub fn violations(edges: &[Edge], rules: &[Rule]) -> Vec<Violation> {
    let mut found = Vec::new();
    let normal = normal_adjacency(edges);

    for rule in rules {
        for from in rule.from {
            for forbidden in rule.forbidden {
                if let Some(path) = reach(&normal, from, forbidden, rule.transitive) {
                    found.push(Violation {
                        from: (*from).to_owned(),
                        to: (*forbidden).to_owned(),
                        path,
                        because: rule.because,
                    });
                }
            }
        }
    }
    found
}

/// Find test-only crates used as shipping dependencies.
#[must_use]
pub fn test_only_violations(edges: &[Edge], test_only: &[&str]) -> Vec<Violation> {
    edges
        .iter()
        .filter(|e| e.kind == DepKind::Normal && test_only.contains(&e.to.as_str()))
        .map(|e| Violation {
            from: e.from.clone(),
            to: e.to.clone(),
            path: vec![e.from.clone(), e.to.clone()],
            because: "test doubles must never ship in a release binary",
        })
        .collect()
}

fn normal_adjacency(edges: &[Edge]) -> HashMap<&str, BTreeSet<&str>> {
    let mut map: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    for edge in edges.iter().filter(|e| e.kind == DepKind::Normal) {
        map.entry(edge.from.as_str())
            .or_default()
            .insert(edge.to.as_str());
    }
    map
}

/// Breadth-first search returning the path if `target` is reachable.
fn reach(
    adjacency: &HashMap<&str, BTreeSet<&str>>,
    from: &str,
    target: &str,
    transitive: bool,
) -> Option<Vec<String>> {
    if !transitive {
        return adjacency.get(from).and_then(|deps| {
            deps.contains(target)
                .then(|| vec![from.to_owned(), target.to_owned()])
        });
    }

    let mut seen: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<Vec<&str>> = VecDeque::new();
    queue.push_back(vec![from]);
    seen.insert(from);

    while let Some(path) = queue.pop_front() {
        let tail = *path.last().expect("path is never empty");
        if let Some(deps) = adjacency.get(tail) {
            for dep in deps {
                if *dep == target {
                    let mut full: Vec<String> = path.iter().map(|s| (*s).to_owned()).collect();
                    full.push((*dep).to_owned());
                    return Some(full);
                }
                if seen.insert(dep) {
                    let mut next = path.clone();
                    next.push(dep);
                    queue.push_back(next);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRATEGY_RULE: &[Rule] = &[Rule {
        from: &["tool-strategy"],
        forbidden: &["tool-signer"],
        transitive: true,
        because: "test rule",
    }];

    #[test]
    fn a_clean_graph_has_no_violations() {
        let edges = vec![
            Edge::new("tool-strategy", "tool-types", DepKind::Normal),
            Edge::new("tool-signer", "tool-types", DepKind::Normal),
        ];
        assert!(violations(&edges, STRATEGY_RULE).is_empty());
    }

    #[test]
    fn a_direct_forbidden_edge_is_caught() {
        let edges = vec![Edge::new("tool-strategy", "tool-signer", DepKind::Normal)];
        let found = violations(&edges, STRATEGY_RULE);
        assert_eq!(
            found.len(),
            1,
            "expected exactly one violation, got {found:?}"
        );
        assert_eq!(found[0].path, vec!["tool-strategy", "tool-signer"]);
    }

    #[test]
    fn an_indirect_forbidden_edge_is_caught_and_the_path_is_reported() {
        let edges = vec![
            Edge::new("tool-strategy", "tool-helper", DepKind::Normal),
            Edge::new("tool-helper", "tool-signer", DepKind::Normal),
        ];
        let found = violations(&edges, STRATEGY_RULE);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].path,
            vec!["tool-strategy", "tool-helper", "tool-signer"]
        );
    }

    #[test]
    fn dev_dependencies_do_not_count_as_shipping_edges() {
        let edges = vec![Edge::new("tool-strategy", "tool-signer", DepKind::Dev)];
        assert!(
            violations(&edges, STRATEGY_RULE).is_empty(),
            "a dev-dependency is test-only and must not trip a shipping rule"
        );
    }

    #[test]
    fn cycles_do_not_hang_the_search() {
        let edges = vec![
            Edge::new("tool-strategy", "a", DepKind::Normal),
            Edge::new("a", "b", DepKind::Normal),
            Edge::new("b", "a", DepKind::Normal),
        ];
        assert!(violations(&edges, STRATEGY_RULE).is_empty());
    }

    #[test]
    fn testkit_as_a_normal_dependency_is_a_violation() {
        let edges = vec![Edge::new("tool-risk", "tool-testkit", DepKind::Normal)];
        assert_eq!(test_only_violations(&edges, TEST_ONLY_CRATES).len(), 1);
    }

    #[test]
    fn testkit_as_a_dev_dependency_is_fine() {
        let edges = vec![Edge::new("tool-risk", "tool-testkit", DepKind::Dev)];
        assert!(test_only_violations(&edges, TEST_ONLY_CRATES).is_empty());
    }

    #[test]
    fn real_rules_are_self_consistent() {
        // A crate must not be forbidden from depending on itself, which would
        // make the rule set unsatisfiable.
        for rule in RULES {
            for from in rule.from {
                assert!(
                    !rule.forbidden.contains(from),
                    "{from} is forbidden from depending on itself"
                );
            }
        }
    }
}
