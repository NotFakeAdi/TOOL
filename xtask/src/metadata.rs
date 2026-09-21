//! Reading the workspace: cargo metadata for the dependency graph, and a
//! plain directory walk for the source scan.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

use crate::rules::{DepKind, Edge};

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_members: Vec<String>,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    kind: Option<String>,
}

/// Workspace root: the directory containing the root `Cargo.toml`.
/// The workspace root.
pub fn root() -> PathBuf {
    workspace_root()
}

fn workspace_root() -> PathBuf {
    // xtask is always run from the workspace root by `cargo xtask`, but fall
    // back to the manifest directory's parent so direct invocation works too.
    std::env::var("CARGO_MANIFEST_DIR").map_or_else(
        |_| PathBuf::from("."),
        |dir| {
            PathBuf::from(dir)
                .parent()
                .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
        },
    )
}

/// Every dependency edge between workspace members.
///
/// # Errors
/// If `cargo metadata` cannot be run or its output cannot be parsed.
pub fn workspace_edges() -> io::Result<Vec<Edge>> {
    let output = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned()))
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(workspace_root())
        .output()?;

    if !output.status.success() {
        return Err(io::Error::other(format!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    let metadata: Metadata = serde_json::from_slice(&output.stdout).map_err(io::Error::other)?;

    let member_names: Vec<&str> = metadata
        .packages
        .iter()
        .filter(|p| metadata.workspace_members.contains(&p.id))
        .map(|p| p.name.as_str())
        .collect();

    let mut edges = Vec::new();
    for package in &metadata.packages {
        if !member_names.contains(&package.name.as_str()) {
            continue;
        }
        for dependency in &package.dependencies {
            if !member_names.contains(&dependency.name.as_str()) {
                continue; // external crates are not subject to these rules
            }
            let kind = match dependency.kind.as_deref() {
                Some("dev") => DepKind::Dev,
                Some("build") => DepKind::Build,
                _ => DepKind::Normal,
            };
            edges.push(Edge::new(&package.name, &dependency.name, kind));
        }
    }
    Ok(edges)
}

/// Read every `.rs` file under `crates/`, as (workspace-relative path, contents).
///
/// # Errors
/// If a directory cannot be read.
pub fn read_rust_sources() -> io::Result<Vec<(String, String)>> {
    let root = workspace_root();
    let mut files = Vec::new();
    collect(&root.join("crates"), &root, &mut files)?;
    Ok(files)
}

fn collect(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) -> io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        if name == "target" {
            continue;
        }
        if path.is_dir() {
            collect(&path, root, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((relative, std::fs::read_to_string(&path)?));
        }
    }
    Ok(())
}
