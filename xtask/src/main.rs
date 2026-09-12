//! Workspace guard rails.
//!
//! `cargo xtask check` enforces the architectural rules that the design
//! documents describe, so they are build failures rather than prose:
//!
//! - crate dependency rules (`docs/ARCHITECTURE.md` §5.1)
//! - vocabulary rules (no floats in money types, compute-unit vocabulary
//!   confined to the v0 transaction format, no serialization in the signer)

mod greps;
mod metadata;
mod rules;

use std::process::ExitCode;

fn main() -> ExitCode {
    let command = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "check".to_owned());
    match command.as_str() {
        "check" => run_check(),
        "check-deps" => run_deps(),
        "check-greps" => run_greps(),
        other => {
            eprintln!("unknown command '{other}'; expected check | check-deps | check-greps");
            ExitCode::from(2)
        }
    }
}

fn run_check() -> ExitCode {
    let deps = run_deps();
    let greps = run_greps();
    if deps == ExitCode::SUCCESS && greps == ExitCode::SUCCESS {
        println!("xtask: all architectural checks passed");
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn run_deps() -> ExitCode {
    let edges = match metadata::workspace_edges() {
        Ok(edges) => edges,
        Err(err) => {
            eprintln!("xtask: could not read cargo metadata: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut failures = rules::violations(&edges, rules::RULES);
    failures.extend(rules::test_only_violations(&edges, rules::TEST_ONLY_CRATES));

    if failures.is_empty() {
        println!(
            "xtask: dependency rules ok ({} internal edges checked)",
            edges.len()
        );
        ExitCode::SUCCESS
    } else {
        eprintln!("xtask: {} dependency rule violation(s):", failures.len());
        for failure in &failures {
            eprintln!("  {failure}");
        }
        ExitCode::FAILURE
    }
}

fn run_greps() -> ExitCode {
    let files = match metadata::read_rust_sources() {
        Ok(files) => files,
        Err(err) => {
            eprintln!("xtask: could not read sources: {err}");
            return ExitCode::FAILURE;
        }
    };

    let failures = greps::scan(&files, greps::GREP_RULES);
    if failures.is_empty() {
        println!("xtask: vocabulary rules ok ({} files scanned)", files.len());
        ExitCode::SUCCESS
    } else {
        eprintln!("xtask: {} vocabulary violation(s):", failures.len());
        for failure in &failures {
            eprintln!("  {failure}");
        }
        ExitCode::FAILURE
    }
}
