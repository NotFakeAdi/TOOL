//! Vocabulary rules: identifiers that may only appear in certain crates.
//!
//! These are mechanical guards for decisions that are otherwise easy to erode:
//! no floating point in money types, no compute-unit vocabulary outside the v0
//! transaction format (ADR-027), and no serialization derives in the signer.
//!
//! The scanner is pure over (path, contents) pairs so it can be tested without
//! a filesystem.

use std::fmt;

/// A forbidden identifier and where it is permitted.
#[derive(Clone, Debug)]
pub struct GrepRule {
    /// Substrings that trip the rule.
    pub needles: &'static [&'static str],
    /// Path prefixes (forward-slash, workspace-relative) the rule applies to.
    pub applies_to: &'static [&'static str],
    /// Path prefixes exempted from the rule.
    pub allowed_in: &'static [&'static str],
    /// Why the rule exists.
    pub because: &'static str,
}

/// A file that broke a vocabulary rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrepViolation {
    /// File that contains the forbidden identifier.
    pub path: String,
    /// The identifier found.
    pub needle: String,
    /// Line number, 1-based.
    pub line: usize,
    /// Why the rule exists.
    pub because: &'static str,
}

impl fmt::Display for GrepViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}: '{}' is not allowed here - {}",
            self.path, self.line, self.needle, self.because
        )
    }
}

/// The vocabulary rules for this workspace.
pub const GREP_RULES: &[GrepRule] = &[
    GrepRule {
        needles: &["f64", "f32"],
        applies_to: &["crates/types/"],
        allowed_in: &[],
        because: "money is integers; floating point must not exist in the money types",
    },
    GrepRule {
        needles: &[
            "cu_price",
            "compute_unit_price",
            "compute_unit_limit",
            "micro_lamports",
            "cu_limit",
        ],
        applies_to: &["crates/"],
        // The format crate, plus the Yellowstone converter, which must read
        // the provider's v1 configuration fields by their protobuf names.
        allowed_in: &[
            "crates/txfmt/",
            "crates/ingest/src/chain.rs",
            "crates/ingest/tests/chain_conversion.rs",
        ],
        because: "compute-unit vocabulary belongs to the transaction format layer only (ADR-027)",
    },
    GrepRule {
        needles: &["Serialize", "Deserialize", "serde"],
        applies_to: &["crates/signer/"],
        allowed_in: &[],
        because: "key material must have no serialization path",
    },
    GrepRule {
        needles: &[
            "Keypair",
            "solana_signer",
            "sendTransaction",
            "sendBundle",
            "ureq",
            "reqwest",
            "TcpStream",
        ],
        applies_to: &[
            "crates/adapters/",
            "crates/chain-tx/",
            "crates/token-safety/",
            "crates/adapter-conformance/",
        ],
        allowed_in: &[],
        because: "Phase 2 is non-executing: adapters and their execution tests hold no keys, open no connections and submit nothing",
    },
];

/// Scan in-memory files against the rules.
#[must_use]
pub fn scan(files: &[(String, String)], rules: &[GrepRule]) -> Vec<GrepViolation> {
    let mut found = Vec::new();
    for (path, contents) in files {
        let normalized = path.replace('\\', "/");
        for rule in rules {
            let applies = rule.applies_to.iter().any(|p| normalized.contains(p));
            let allowed = rule.allowed_in.iter().any(|p| normalized.contains(p));
            if !applies || allowed {
                continue;
            }
            for (index, line) in contents.lines().enumerate() {
                let trimmed = line.trim_start();
                // Prose is not code. A doc comment that explains a rule
                // ("money is integers, so no f64 here") must not trip it,
                // while `#[derive(Serialize)] // note` still does, because
                // that line does not *start* as a comment.
                if trimmed.starts_with("//")
                    || trimmed.starts_with("/*")
                    || trimmed.starts_with('*')
                {
                    continue;
                }
                // A line may explicitly opt out, but must say why.
                if line.contains("xtask:allow") {
                    continue;
                }
                for needle in rule.needles {
                    if line.contains(needle) {
                        found.push(GrepViolation {
                            path: normalized.clone(),
                            needle: (*needle).to_owned(),
                            line: index + 1,
                            because: rule.because,
                        });
                    }
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLOAT_RULE: &[GrepRule] = &[GrepRule {
        needles: &["f64"],
        applies_to: &["crates/types/"],
        allowed_in: &[],
        because: "test rule",
    }];

    #[test]
    fn a_forbidden_identifier_in_a_covered_path_is_caught() {
        let files = vec![(
            "crates/types/src/amount.rs".to_owned(),
            "let x: f64 = 1.0;".to_owned(),
        )];
        let found = scan(&files, FLOAT_RULE);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].line, 1);
    }

    #[test]
    fn the_same_identifier_outside_the_covered_path_is_ignored() {
        let files = vec![(
            "crates/other/src/lib.rs".to_owned(),
            "let x: f64 = 1.0;".to_owned(),
        )];
        assert!(scan(&files, FLOAT_RULE).is_empty());
    }

    #[test]
    fn allowed_in_exempts_a_subtree() {
        let rules: &[GrepRule] = &[GrepRule {
            needles: &["cu_price"],
            applies_to: &["crates/"],
            allowed_in: &["crates/txfmt/"],
            because: "test rule",
        }];
        let inside = vec![(
            "crates/txfmt/src/v0.rs".to_owned(),
            "let cu_price = 1;".to_owned(),
        )];
        let outside = vec![(
            "crates/risk/src/lib.rs".to_owned(),
            "let cu_price = 1;".to_owned(),
        )];
        assert!(
            scan(&inside, rules).is_empty(),
            "the owning crate may use its own vocabulary"
        );
        assert_eq!(scan(&outside, rules).len(), 1, "other crates may not");
    }

    #[test]
    fn an_explicit_opt_out_is_honoured() {
        let files = vec![(
            "crates/types/src/x.rs".to_owned(),
            "let x: f64 = 1.0; // xtask:allow documented reason".to_owned(),
        )];
        assert!(scan(&files, FLOAT_RULE).is_empty());
    }

    #[test]
    fn prose_explaining_a_rule_does_not_trip_it() {
        let files = vec![(
            "crates/types/src/amount.rs".to_owned(),
            "//! Money is integers. There is no f64 in this file.\n// not even an f64 here\nlet x: u64 = 1;"
                .to_owned(),
        )];
        assert!(scan(&files, FLOAT_RULE).is_empty(), "comments are not code");
    }

    #[test]
    fn code_with_a_trailing_comment_still_trips() {
        let files = vec![(
            "crates/types/src/amount.rs".to_owned(),
            "let x: f64 = 1.0; // explaining myself".to_owned(),
        )];
        assert_eq!(
            scan(&files, FLOAT_RULE).len(),
            1,
            "a comment must not launder real code"
        );
    }

    #[test]
    fn line_numbers_are_one_based() {
        let files = vec![(
            "crates/types/src/x.rs".to_owned(),
            "ok\nok\nlet x: f64;".to_owned(),
        )];
        assert_eq!(scan(&files, FLOAT_RULE)[0].line, 3);
    }
}
