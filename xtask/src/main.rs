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

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use tool_storage_guard::{Bytes, Floors, Verdict};

fn main() -> ExitCode {
    let command = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "check".to_owned());
    match command.as_str() {
        "check" => run_check(),
        "check-deps" => run_deps(),
        "check-greps" => run_greps(),
        "storage" => run_storage(),
        other => {
            eprintln!(
                "unknown command '{other}'; expected check | check-deps | check-greps | storage"
            );
            ExitCode::from(2)
        }
    }
}

/// Report host-drive headroom and the size of everything this workspace
/// writes, and fail below the refusal floor.
///
/// Two drives are measured: the workspace's own drive (source, fixtures and,
/// since the distribution moved there on 2026-09-22, the WSL virtual disk that
/// holds the build directory; docs/18-environment.md §2.2) and, under WSL, the
/// Windows system drive `/mnt/c`, whose exhaustion stalls the whole machine.
/// On CI only the workspace drive exists.
fn run_storage() -> ExitCode {
    let floors = Floors::default();
    let mut hosts = vec![("workspace", PathBuf::from("."))];
    if Path::new("/mnt/c").is_dir() {
        hosts.push(("system", PathBuf::from("/mnt/c")));
    }
    let mut worst = Verdict::Ok;
    for (label, host) in &hosts {
        let space = match tool_storage_guard::disk_space(host) {
            Ok(space) => space,
            Err(err) => {
                eprintln!("xtask: storage measurement failed, which is itself a failure: {err}");
                return ExitCode::FAILURE;
            }
        };
        println!(
            "storage: {label} drive ({}) free {} of {} (warn < {}, refuse < {})",
            host.display(),
            Bytes(space.available),
            Bytes(space.size),
            Bytes(floors.warn),
            Bytes(floors.fail)
        );
        worst = match (worst, floors.classify(space)) {
            (Verdict::Critical, _) | (_, Verdict::Critical) => Verdict::Critical,
            (Verdict::Low, _) | (_, Verdict::Low) => Verdict::Low,
            _ => Verdict::Ok,
        };
    }
    let target =
        std::env::var("CARGO_TARGET_DIR").map_or_else(|_| PathBuf::from("target"), PathBuf::from);
    for (label, path) in [
        ("build dir", target),
        ("fixtures", PathBuf::from("fixtures")),
    ] {
        match tool_storage_guard::tree_size(&path) {
            Ok(size) => println!("storage: {label} {} = {}", path.display(), Bytes(size)),
            Err(err) => println!("storage: {label} {} not measured: {err}", path.display()),
        }
    }
    match worst {
        Verdict::Ok => ExitCode::SUCCESS,
        Verdict::Low => {
            println!("storage: WARNING free space is below the warning floor");
            ExitCode::SUCCESS
        }
        Verdict::Critical => {
            eprintln!("storage: CRITICAL free space is below the refusal floor");
            ExitCode::FAILURE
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
