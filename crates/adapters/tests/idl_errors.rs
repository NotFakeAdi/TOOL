//! Error tables against the programs' own on-chain Anchor IDLs, recorded
//! with provenance by `fixture-recorder idl` (fixtures/programs/idl-manifest.json).
//!
//! Every error the IDL declares must map, under the IDL's name. PumpSwap's
//! on-chain IDL is older than its deployed program: the adapter also maps
//! newer codes observed from the program (6059 onwards), which the IDL does
//! not list; those are checked not to collide with any IDL code.

use std::fs;
use std::path::Path;

use serde_json::Value;
use tool_adapters::{pump, pumpswap};

type Table = fn(u32) -> Option<(tool_adapters::FailureClass, &'static str)>;

fn idl_errors(name: &str) -> Vec<(u32, String)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/programs")
        .join(format!("{name}.idl.json"));
    let bytes = fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    // The manifest's hash is the proof this is the recorded IDL.
    let manifest: Value = serde_json::from_slice(
        &fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/programs/idl-manifest.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let entry = manifest["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name)
        .expect("manifest entry");
    assert_eq!(
        entry["blake3"].as_str().unwrap(),
        blake3::hash(&bytes).to_hex().as_str(),
        "{name} IDL does not match its recorded hash"
    );
    let idl: Value = serde_json::from_slice(&bytes).unwrap();
    idl["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                u32::try_from(e["code"].as_u64().unwrap()).unwrap(),
                e["name"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn check(name: &str, table: Table) -> usize {
    let errors = idl_errors(name);
    assert!(!errors.is_empty(), "{name}: IDL has no errors");
    let mut problems = Vec::new();
    for (code, idl_name) in &errors {
        match table(*code) {
            Some((_, ours)) if ours == idl_name => {}
            Some((_, ours)) => {
                problems.push(format!("{code}: adapter says {ours}, IDL says {idl_name}"))
            }
            None => problems.push(format!("{code}: {idl_name} is not mapped")),
        }
    }
    assert!(problems.is_empty(), "{name}:\n{}", problems.join("\n"));
    errors.len()
}

#[test]
fn every_pump_idl_error_is_mapped_under_its_idl_name() {
    assert_eq!(check("pump", pump::program_error), 94);
}

#[test]
fn every_pumpswap_idl_error_is_mapped_and_newer_codes_do_not_collide() {
    let declared = check("pump-amm", pumpswap::program_error);
    assert_eq!(declared, 59);
    let idl: Vec<u32> = idl_errors("pump-amm").into_iter().map(|(c, _)| c).collect();
    let newer: Vec<u32> = (6000..6200)
        .filter(|c| pumpswap::program_error(*c).is_some() && !idl.contains(c))
        .collect();
    assert!(
        newer.iter().all(|c| *c >= 6059),
        "codes outside the IDL below its range: {newer:?}"
    );
}
