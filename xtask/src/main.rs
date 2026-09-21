//! Workspace guard rails.
//!
//! `cargo xtask check` enforces the architectural rules that the design
//! documents describe, so they are build failures rather than prose:
//!
//! - crate dependency rules (`docs/ARCHITECTURE.md` §5.1)
//! - vocabulary rules (no floats in money types, compute-unit vocabulary
//!   confined to the v0 transaction format, no serialization in the signer)

mod deploy;
mod greps;
mod metadata;
mod region;
mod rules;
mod secrets;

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
        "check-deploy" => run_deploy(),
        "check-secrets" => run_secrets(),
        "storage" => run_storage(),
        "region" => run_region(),
        other => {
            eprintln!(
                "unknown command '{other}'; expected check | check-deps | check-greps | check-deploy | check-secrets | storage | region"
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
    let deploy = run_deploy();
    let secrets = run_secrets();
    if [deps, greps, deploy, secrets]
        .iter()
        .all(|c| *c == ExitCode::SUCCESS)
    {
        println!("xtask: all architectural checks passed");
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn run_deploy() -> ExitCode {
    let root = metadata::root();
    let read = |p: &str| std::fs::read_to_string(root.join(p));
    let (rules, runbook, alerts_src, metrics_src) = match (
        read("deploy/prometheus/alerts.yml"),
        read("docs/runbook.md"),
        read("crates/alerts/src/lib.rs"),
        read("crates/metrics/src/lib.rs"),
    ) {
        (Ok(a), Ok(b), Ok(c), Ok(d)) => (a, b, c, d),
        _ => {
            eprintln!("xtask: deploy check could not read its inputs");
            return ExitCode::FAILURE;
        }
    };
    let mut dashboards = String::new();
    if let Ok(entries) = std::fs::read_dir(root.join("deploy/grafana")) {
        for e in entries.flatten() {
            if e.path().extension().is_some_and(|x| x == "json") {
                dashboards.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
            }
        }
    }
    let sources: Vec<(String, String)> = match metadata::read_rust_sources() {
        Ok(files) => files
            .into_iter()
            .filter(|(path, _)| path.contains("/src/"))
            .collect(),
        Err(err) => {
            eprintln!("xtask: could not read sources: {err}");
            return ExitCode::FAILURE;
        }
    };
    let problems = deploy::problems(&deploy::Inputs {
        rules: &rules,
        dashboards: &dashboards,
        runbook: &runbook,
        sources: &sources,
        alerts_src: &alerts_src,
        metrics_src: &metrics_src,
    });
    if problems.is_empty() {
        println!(
            "xtask: deploy rules ok ({} alerts, dashboards and runbook consistent with exported metrics)",
            deploy::alert_names(&rules).len()
        );
        ExitCode::SUCCESS
    } else {
        eprintln!("xtask: {} deploy inconsistency(ies):", problems.len());
        for p in &problems {
            eprintln!("  {p}");
        }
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

/// `cargo run -p xtask -- region [--samples N] [host:port ...]`: TCP
/// handshake RTT to every Jito block-engine region, plus any extra endpoints
/// (RPC, gRPC providers). Measures this host only.
fn run_region() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let mut samples = 5usize;
    let mut extra = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--samples" {
            samples = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(5);
            i += 2;
        } else {
            extra.push(args[i].clone());
            i += 1;
        }
    }
    let timeout = std::time::Duration::from_secs(3);
    let mut results = Vec::new();
    for (label, host) in region::JITO_MAINNET
        .iter()
        .chain(region::JITO_TESTNET.iter())
    {
        results.push(region::measure(label, host, 443, samples, timeout));
    }
    for endpoint in &extra {
        let (host, port) = endpoint
            .rsplit_once(':')
            .and_then(|(h, p)| p.parse().ok().map(|p| (h, p)))
            .unwrap_or((endpoint.as_str(), 443));
        results.push(region::measure(endpoint, host, port, samples, timeout));
    }
    print!("{}", region::table(results));
    ExitCode::SUCCESS
}

/// Scan every file git tracks for secret material.
fn run_secrets() -> ExitCode {
    let root = metadata::root();
    let listed = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output();
    let Ok(listed) = listed.map(|o| o.stdout) else {
        eprintln!("xtask: secret scan needs git to list tracked files");
        return ExitCode::FAILURE;
    };
    let mut findings = Vec::new();
    let mut scanned = 0usize;
    for path in listed.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let path = String::from_utf8_lossy(path).into_owned();
        let Ok(bytes) = std::fs::read(root.join(&path)) else {
            continue; // deleted in the working tree
        };
        let Ok(text) = String::from_utf8(bytes) else {
            // Binary (program dumps): only the name can mark it.
            findings.extend(secrets::scan_file(&path, ""));
            continue;
        };
        scanned += 1;
        findings.extend(secrets::scan_file(&path, &text));
    }
    if findings.is_empty() {
        println!("xtask: secret scan ok ({scanned} text files)");
        ExitCode::SUCCESS
    } else {
        eprintln!("xtask: {} possible secret(s):", findings.len());
        for f in &findings {
            eprintln!("  {}:{}: {}", f.path, f.line, f.what);
        }
        ExitCode::FAILURE
    }
}
