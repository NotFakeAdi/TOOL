//! Records mainnet fixtures from a JSON-RPC endpoint, with provenance.
//!
//! This is an **offline, slow, development-only** tool (Phase 2 decision 3):
//! the free public RPC is used to build a fixture corpus, never as an ingest
//! path or a latency source. It is a binary with no library target, so no
//! crate can depend on it.
//!
//! Every file it writes is listed in a `manifest.json` next to it with the
//! endpoint, the exact method and parameters, the context slot, the time of
//! recording and a blake3 hash of the file, so tests can prove a fixture is
//! the recorded one. Selection is mechanical and stated in the manifest: the
//! tool records contiguous runs of signatures, unfiltered, so a corpus cannot
//! be cherry-picked to make an adapter look right.
//!
//! Before every write it checks the host drive against the storage floor and
//! the corpus against a byte cap, and stops if either is exceeded.
//!
//! Usage:
//!
//! ```text
//! fixture-recorder sample     <out-dir> <address> <count>
//! fixture-recorder successful <out-dir> <address> <count>
//! fixture-recorder invoking   <out-dir> <address> <count>
//! fixture-recorder failing    <out-dir> <address> <count>
//! fixture-recorder failing-code <out-dir> <address> <count> <code,code,...>
//! fixture-recorder history  <out-dir> <address> <count>
//! fixture-recorder tx       <out-dir> <signature>...
//! fixture-recorder accounts <out-file> <address>...
//! fixture-recorder program  <out-dir> <name> <program-id>
//! fixture-recorder idl      <out-dir> <name> <program-id>
//! ```

mod rpc;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{Value, json};
use tool_storage_guard::{Bytes, DEFAULT_FAIL_BYTES};

use crate::rpc::{Rpc, RpcError};

/// Hard cap on bytes this tool will write in one invocation.
const MAX_BYTES_PER_RUN: u64 = 64 * 1024 * 1024;

/// The path whose free space is the ceiling for what this tool writes:
/// fixtures go into the workspace, so the workspace's own drive (`E:` since
/// the 2026-09-21 move; docs/18-environment.md §2.1).
fn host_path() -> PathBuf {
    PathBuf::from(".")
}

#[derive(Debug, thiserror::Error)]
enum RecordError {
    #[error(transparent)]
    Rpc(#[from] RpcError),
    #[error(transparent)]
    Storage(#[from] tool_storage_guard::StorageError),
    #[error("io error on {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("{0}")]
    Invalid(String),
    #[error("byte cap reached: {written} written, cap {cap}")]
    Cap { written: Bytes, cap: Bytes },
}

struct Writer {
    written: u64,
    host: PathBuf,
}

impl Writer {
    fn new() -> Self {
        Self {
            written: 0,
            host: host_path(),
        }
    }

    /// Write a file after checking the storage floor and the byte cap.
    fn write(&mut self, path: &Path, bytes: &[u8]) -> Result<String, RecordError> {
        tool_storage_guard::ensure_above(&self.host, DEFAULT_FAIL_BYTES)?;
        let next = self.written + bytes.len() as u64;
        if next > MAX_BYTES_PER_RUN {
            return Err(RecordError::Cap {
                written: Bytes(self.written),
                cap: Bytes(MAX_BYTES_PER_RUN),
            });
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| RecordError::Io {
                path: parent.display().to_string(),
                source,
            })?;
        }
        fs::write(path, bytes).map_err(|source| RecordError::Io {
            path: path.display().to_string(),
            source,
        })?;
        self.written = next;
        Ok(blake3::hash(bytes).to_hex().to_string())
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn pretty(value: &Value) -> Vec<u8> {
    let mut out = serde_json::to_vec_pretty(value).unwrap_or_default();
    out.push(b'\n');
    out
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let endpoint = std::env::var("FIXTURE_RPC_URL")
        .unwrap_or_else(|_| "https://api.mainnet-beta.solana.com".to_owned());
    let rpc = Rpc::new(endpoint);
    let result = match args.first().map(String::as_str) {
        Some("sample") if args.len() == 4 => {
            record_signatures(&rpc, &args[1], &args[2], &args[3], Selection::All, "sample")
        }
        Some("successful") if args.len() == 4 => record_signatures(
            &rpc,
            &args[1],
            &args[2],
            &args[3],
            Selection::SucceededOnly,
            "successful",
        ),
        Some("invoking") if args.len() == 4 => record_signatures(
            &rpc,
            &args[1],
            &args[2],
            &args[3],
            Selection::SucceededInvoking,
            "invoking",
        ),
        Some("failing-code") if args.len() == 5 => {
            let codes: Result<Vec<u32>, _> = args[4].split(',').map(str::parse::<u32>).collect();
            match codes {
                Ok(codes) => record_signatures(
                    &rpc,
                    &args[1],
                    &args[2],
                    &args[3],
                    Selection::FailedWithCode(Box::leak(codes.into_boxed_slice())),
                    "failing-code",
                ),
                Err(_) => Err(RecordError::Invalid(format!(
                    "`{}` is not a comma-separated list of error codes",
                    args[4]
                ))),
            }
        }
        Some("failing") if args.len() == 4 => record_signatures(
            &rpc,
            &args[1],
            &args[2],
            &args[3],
            Selection::FailedInvoking,
            "failing",
        ),
        Some("history") if args.len() == 4 => record_signatures(
            &rpc,
            &args[1],
            &args[2],
            &args[3],
            Selection::All,
            "history",
        ),
        Some("tx") if args.len() >= 3 => record_named(&rpc, &args[1], &args[2..]),
        Some("accounts") if args.len() >= 3 => record_accounts(&rpc, &args[1], &args[2..]),
        Some("program") if args.len() == 4 => dump_program(&rpc, &args[1], &args[2], &args[3]),
        Some("idl") if args.len() == 4 => dump_idl(&rpc, &args[1], &args[2], &args[3]),
        _ => {
            eprintln!(
                "usage:\n  fixture-recorder sample <out-dir> <address> <count>\n  fixture-recorder successful <out-dir> <address> <count>\n  fixture-recorder invoking <out-dir> <address> <count>\n  fixture-recorder failing <out-dir> <address> <count>\n  fixture-recorder failing-code <out-dir> <address> <count> <code,code,...>\n  fixture-recorder history <out-dir> <address> <count>\n  fixture-recorder tx <out-dir> <signature>...\n  fixture-recorder accounts <out-file> <address>...\n  fixture-recorder program <out-dir> <name> <program-id>"
            );
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("fixture-recorder: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Which signatures a run keeps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Selection {
    /// Every signature, contiguous.
    All,
    /// Only those `getSignaturesForAddress` itself reports as succeeded
    /// (`err == null`). The filter is the RPC's own status field, never
    /// anything an adapter decides, so it cannot select for decodability.
    SucceededOnly,
    /// Succeeded, and the address is actually *invoked* as a program
    /// somewhere in the transaction (top level or inner). Most signatures a
    /// program accumulates only mention it as an account: 50% for PumpSwap
    /// and 74-79% for the Raydium programs in the recorded samples. The test
    /// is "was this program id invoked", which is structural and independent
    /// of whether any adapter can decode the instruction.
    SucceededInvoking,
    /// Failed, and the address is invoked somewhere in the transaction.
    /// Evidence for error classification.
    FailedInvoking,
    /// Failed with one of the given program error codes, as reported in the
    /// signature list's own `err` field, and the address is invoked. The
    /// codes are the ones a protocol documents (for example its slippage
    /// errors), which is how failure evidence is gathered without asking any
    /// adapter to interpret anything.
    FailedWithCode(&'static [u32]),
}

impl Selection {
    /// Whether the transaction body must be inspected before keeping it.
    const fn inspects_transaction(self) -> bool {
        matches!(
            self,
            Self::SucceededInvoking | Self::FailedInvoking | Self::FailedWithCode(_)
        )
    }

    /// Filter on the signature list entry alone.
    fn accepts_signature(self, entry: &Value) -> bool {
        let succeeded = entry.get("err").is_some_and(Value::is_null);
        match self {
            Self::All => true,
            Self::SucceededOnly | Self::SucceededInvoking => succeeded,
            Self::FailedInvoking => !succeeded,
            Self::FailedWithCode(codes) => {
                !succeeded
                    && entry
                        .get("err")
                        .and_then(|e| e.get("InstructionError"))
                        .and_then(Value::as_array)
                        .and_then(|pair| pair.get(1))
                        .and_then(|error| error.get("Custom"))
                        .and_then(Value::as_u64)
                        .is_some_and(|code| {
                            u32::try_from(code).is_ok_and(|code| codes.contains(&code))
                        })
            }
        }
    }

    fn rule(self, count: usize, address: &str, scanned: usize) -> String {
        match self {
            Self::All => format!(
                "the newest {count} signatures returned by getSignaturesForAddress for {address} at finalized commitment, contiguous and unfiltered; every one is recorded unless listed in `skipped` with the reason"
            ),
            Self::SucceededOnly => format!(
                "the newest {count} signatures returned by getSignaturesForAddress for {address} at finalized commitment whose own `err` field is null, in order, out of {scanned} scanned; nothing else is filtered, and every kept signature is recorded unless listed in `skipped` with the reason"
            ),
            Self::SucceededInvoking => format!(
                "the newest {count} signatures for {address} at finalized commitment that both (a) have a null `err` and (b) invoke {address} as a program in a top-level or inner instruction, in order, out of {scanned} scanned; the invocation test is structural and independent of any adapter, and every kept signature is recorded unless listed in `skipped` with the reason"
            ),
            Self::FailedInvoking => format!(
                "the newest {count} signatures for {address} at finalized commitment that both (a) have a non-null `err` and (b) invoke {address} as a program in a top-level or inner instruction, in order, out of {scanned} scanned; the invocation test is structural and independent of any adapter"
            ),
            Self::FailedWithCode(codes) => format!(
                "the newest {count} signatures for {address} at finalized commitment whose own `err` is an InstructionError with a Custom code in {codes:?} and which invoke {address} as a program, in order, out of {scanned} scanned; the codes are taken from the protocol's published error list and the filter reads only the RPC's own error field"
            ),
        }
    }
}

/// Whether `address` is invoked as a program anywhere in the transaction.
fn invokes_program(tx: &tool_chain_tx::ChainTransaction, address: &tool_types::Pubkey) -> bool {
    tx.invocations()
        .is_ok_and(|invocations| invocations.iter().any(|i| i.program_id == *address))
}

/// Most signature pages a run will scan looking for matches.
const MAX_PAGES: usize = 50;

/// Record the newest `count` signatures touching `address`: contiguous and
/// unfiltered for [`Selection::All`], or the newest `count` succeeded ones.
fn record_signatures(
    rpc: &Rpc,
    out_dir: &str,
    address: &str,
    count: &str,
    selection: Selection,
    kind: &str,
) -> Result<(), RecordError> {
    let count: usize = count
        .parse()
        .map_err(|_| RecordError::Invalid(format!("count `{count}` is not a number")))?;
    let out = PathBuf::from(out_dir);
    let mut writer = Writer::new();
    let started = now_unix();

    let program = tool_chain_tx::pubkey_from_base58(address)
        .map_err(|e| RecordError::Invalid(format!("{address} is not an address: {e}")))?;

    // Page backwards, deciding each signature as it arrives. `finalized` so
    // every recorded transaction is final. Modes that test the transaction
    // body fetch it here, which is why this streams rather than collecting
    // signatures first.
    let mut entries = Vec::new();
    let mut skipped = Vec::new();
    let mut scanned = 0usize;
    let mut dropped_not_invoking = 0usize;
    let mut newest_slot: Option<Value> = None;
    let mut oldest_slot: Option<Value> = None;
    let mut newest_scanned: Option<Value> = None;
    let mut oldest_scanned: Option<Value> = None;
    let mut before: Option<String> = None;
    'paging: for _ in 0..MAX_PAGES {
        if entries.len() >= count {
            break;
        }
        let limit = if selection == Selection::All {
            (count - entries.len()).min(1000)
        } else {
            1000
        };
        let mut params = json!({"limit": limit, "commitment": "finalized"});
        if let Some(b) = &before {
            params["before"] = json!(b);
        }
        let page = rpc.call("getSignaturesForAddress", json!([address, params]))?;
        let page = page
            .as_array()
            .ok_or_else(|| RecordError::Invalid("signature page is not an array".to_owned()))?
            .clone();
        if page.is_empty() {
            break;
        }
        before = page
            .last()
            .and_then(|s| s.get("signature"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if newest_scanned.is_none() {
            newest_scanned = page.first().and_then(|s| s.get("slot")).cloned();
        }
        for entry in page {
            if entries.len() >= count {
                break 'paging;
            }
            scanned += 1;
            oldest_scanned = entry.get("slot").cloned();
            if !selection.accepts_signature(&entry) {
                continue;
            }
            let signature = entry
                .get("signature")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RecordError::Invalid("signature entry without signature".to_owned())
                })?;
            let tx = fetch_transaction(rpc, signature)?;
            if tx.is_null() {
                // Pruned or unavailable: recorded as skipped, never silently.
                skipped.push(
                    json!({"signature": signature, "reason": "getTransaction returned null"}),
                );
                continue;
            }
            // Prove the document converts before keeping it.
            let decoded = match tool_chain_tx::rpc::from_get_transaction(signature, &tx) {
                Ok(decoded) => decoded,
                Err(err) => {
                    skipped.push(
                        json!({"signature": signature, "reason": format!("did not decode: {err}")}),
                    );
                    continue;
                }
            };
            if selection.inspects_transaction() && !invokes_program(&decoded, &program) {
                dropped_not_invoking += 1;
                continue;
            }
            let file = format!("tx/{signature}.json");
            let hash = writer.write(&out.join(&file), &pretty(&tx))?;
            if newest_slot.is_none() {
                newest_slot = tx.get("slot").cloned();
            }
            oldest_slot = tx.get("slot").cloned();
            entries.push(json!({
                "file": file,
                "signature": signature,
                "slot": tx.get("slot"),
                "failed": !tx["meta"]["err"].is_null(),
                "blake3": hash,
            }));
            eprintln!("recorded {signature} ({} of {count})", entries.len());
        }
    }

    let rule = selection.rule(count, address, scanned);
    let manifest = json!({
        "kind": kind,
        "selection": rule,
        "scanned_signatures": scanned,
        "scanned_newest_slot": newest_scanned,
        "scanned_oldest_slot": oldest_scanned,
        "endpoint": rpc.endpoint(),
        "methods": {
            "getSignaturesForAddress": [address, {"limit": "paged up to count", "commitment": "finalized"}],
            "getTransaction": ["<signature>", {"encoding": "base64", "maxSupportedTransactionVersion": 1, "commitment": "finalized"}]
        },
        "address": address,
        "recorded_at_unix": started,
        "newest_slot": newest_slot,
        "oldest_slot": oldest_slot,
        "dropped_not_invoking": dropped_not_invoking,
        "entries": entries,
        "skipped": skipped,
    });
    writer.write(&out.join("manifest.json"), &pretty(&manifest))?;
    eprintln!(
        "done: {} recorded, {} skipped, {} written",
        manifest["entries"].as_array().map_or(0, Vec::len),
        manifest["skipped"].as_array().map_or(0, Vec::len),
        Bytes(writer.written)
    );
    Ok(())
}

fn fetch_transaction(rpc: &Rpc, signature: &str) -> Result<Value, RecordError> {
    Ok(rpc.call(
        "getTransaction",
        json!([signature, {"encoding": "base64", "maxSupportedTransactionVersion": 1, "commitment": "finalized"}]),
    )?)
}

/// Record specific transactions by signature (e.g. a migration found by
/// search). The manifest says they were chosen, not sampled.
fn record_named(rpc: &Rpc, out_dir: &str, signatures: &[String]) -> Result<(), RecordError> {
    let out = PathBuf::from(out_dir);
    let mut writer = Writer::new();
    let manifest_path = out.join("manifest.json");
    let mut manifest: Value = fs::read(&manifest_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| {
            json!({
                "kind": "named",
                "selection": "individually chosen signatures; each entry says why in `note` when given",
                "endpoint": rpc.endpoint(),
                "methods": {"getTransaction": ["<signature>", {"encoding": "base64", "maxSupportedTransactionVersion": 1, "commitment": "finalized"}]},
                "entries": []
            })
        });
    for arg in signatures {
        let (signature, note) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(s, n)| (s, Some(n)));
        let tx = fetch_transaction(rpc, signature)?;
        if tx.is_null() {
            return Err(RecordError::Invalid(format!(
                "{signature}: getTransaction returned null"
            )));
        }
        tool_chain_tx::rpc::from_get_transaction(signature, &tx)
            .map_err(|e| RecordError::Invalid(format!("{signature} did not decode: {e}")))?;
        let file = format!("tx/{signature}.json");
        let hash = writer.write(&out.join(&file), &pretty(&tx))?;
        let entries = manifest["entries"]
            .as_array_mut()
            .ok_or_else(|| RecordError::Invalid("manifest entries is not an array".to_owned()))?;
        entries.retain(|e| e["signature"] != json!(signature));
        entries.push(json!({
            "file": file,
            "signature": signature,
            "slot": tx.get("slot"),
            "failed": !tx["meta"]["err"].is_null(),
            "blake3": hash,
            "recorded_at_unix": now_unix(),
            "note": note,
        }));
        eprintln!("recorded {signature}");
    }
    writer.write(&manifest_path, &pretty(&manifest))?;
    Ok(())
}

/// Record accounts in one `getMultipleAccounts` call, so they share a slot.
fn record_accounts(rpc: &Rpc, out_file: &str, addresses: &[String]) -> Result<(), RecordError> {
    if addresses.len() > 100 {
        return Err(RecordError::Invalid(
            "getMultipleAccounts takes at most 100".to_owned(),
        ));
    }
    let mut writer = Writer::new();
    let started = now_unix();
    let result = rpc.call(
        "getMultipleAccounts",
        json!([addresses, {"encoding": "base64", "commitment": "finalized"}]),
    )?;
    let slot = result["context"]["slot"].clone();
    let values = result["value"]
        .as_array()
        .ok_or_else(|| RecordError::Invalid("value is not an array".to_owned()))?;
    let mut accounts = Vec::new();
    for (address, value) in addresses.iter().zip(values) {
        if value.is_null() {
            accounts.push(json!({"pubkey": address, "exists": false}));
            continue;
        }
        let data = value["data"][0]
            .as_str()
            .ok_or_else(|| RecordError::Invalid(format!("{address}: data is not base64")))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| RecordError::Invalid(format!("{address}: data is not base64")))?;
        accounts.push(json!({
            "pubkey": address,
            "exists": true,
            "owner": value["owner"],
            "lamports": value["lamports"],
            "executable": value["executable"],
            "space": bytes.len(),
            "data_base64": data,
            "data_blake3": blake3::hash(&bytes).to_hex().to_string(),
        }));
    }
    let doc = json!({
        "kind": "accounts",
        "selection": "the listed addresses, fetched together in one getMultipleAccounts call so they share one context slot",
        "endpoint": rpc.endpoint(),
        "method": ["getMultipleAccounts", addresses, {"encoding": "base64", "commitment": "finalized"}],
        "context_slot": slot,
        "recorded_at_unix": started,
        "accounts": accounts,
    });
    writer.write(Path::new(out_file), &pretty(&doc))?;
    eprintln!("recorded {} accounts at slot {slot}", addresses.len());
    Ok(())
}

/// The length of an ELF64 image: the end of its section-header table.
///
/// `e_shoff` (offset 0x28), `e_shentsize` (0x3a) and `e_shnum` (0x3c), all
/// little-endian, as in every Solana program.
fn trim_elf(elf: &[u8]) -> Result<&[u8], RecordError> {
    let field = |at: usize, len: usize| -> Result<u64, RecordError> {
        let bytes = elf
            .get(at..at + len)
            .ok_or_else(|| RecordError::Invalid("ELF header is truncated".to_owned()))?;
        let mut buf = [0u8; 8];
        buf[..len].copy_from_slice(bytes);
        Ok(u64::from_le_bytes(buf))
    };
    let section_table = field(0x28, 8)?;
    let entry_size = field(0x3a, 2)?;
    let count = field(0x3c, 2)?;
    let end = section_table
        .checked_add(entry_size.saturating_mul(count))
        .and_then(|end| usize::try_from(end).ok())
        .ok_or_else(|| RecordError::Invalid("ELF section table is out of range".to_owned()))?;
    if end == 0 || end > elf.len() {
        return Err(RecordError::Invalid(format!(
            "ELF section table ends at {end}, past the {} bytes available",
            elf.len()
        )));
    }
    if elf[end..].iter().any(|b| *b != 0) {
        return Err(RecordError::Invalid(
            "non-zero bytes after the ELF section-header table".to_owned(),
        ));
    }
    Ok(&elf[..end])
}

/// Dump an upgradeable (loader-v3) program's ELF: read the program account
/// to find its program-data account, then strip the program-data header.
///
/// Layouts (loader-v3 `UpgradeableLoaderState`, bincode): `Program` is
/// `u32 tag = 2 ‖ programdata address`; `ProgramData` is `u32 tag = 3 ‖ u64
/// deploy slot ‖ Option<Pubkey> upgrade authority` = 45 bytes, then the ELF.
/// Record the Anchor IDL a program published on chain: the account at
/// `create_with_seed(find_program_address([], program), "anchor:idl",
/// program)`, whose data is an 8-byte discriminator, a 32-byte authority, a
/// u32 length and that many bytes of zlib-compressed JSON.
fn dump_idl(rpc: &Rpc, out_dir: &str, name: &str, program_id: &str) -> Result<(), RecordError> {
    use std::io::Read as _;
    let program = tool_chain_tx::pubkey_from_base58(program_id)
        .map_err(|e| RecordError::Invalid(format!("{program_id}: {e}")))?;
    let (base, _) = tool_adapters::pda::find_program_address(&[], &program)
        .ok_or_else(|| RecordError::Invalid("no program address for the IDL base".into()))?;
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    sha2::Digest::update(&mut hasher, base.as_bytes());
    sha2::Digest::update(&mut hasher, b"anchor:idl");
    sha2::Digest::update(&mut hasher, program.as_bytes());
    let address: [u8; 32] = sha2::Digest::finalize(hasher).into();
    let address = bs58::encode(address).into_string();
    let result = rpc.call(
        "getAccountInfo",
        json!([address, {"encoding": "base64", "commitment": "finalized"}]),
    )?;
    let value = &result["value"];
    if value.is_null() {
        return Err(RecordError::Invalid(format!(
            "{program_id} publishes no on-chain IDL (account {address} does not exist)"
        )));
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(value["data"][0].as_str().unwrap_or_default())
        .map_err(|_| RecordError::Invalid("IDL account data is not base64".into()))?;
    if data.len() < 44 {
        return Err(RecordError::Invalid(
            "IDL account shorter than its header".into(),
        ));
    }
    let len = u32::from_le_bytes([data[40], data[41], data[42], data[43]]) as usize;
    let compressed = data
        .get(44..44 + len)
        .ok_or_else(|| RecordError::Invalid("IDL length exceeds the account".into()))?;
    let mut json_bytes = Vec::new();
    flate2::read::ZlibDecoder::new(compressed)
        .read_to_end(&mut json_bytes)
        .map_err(|e| RecordError::Invalid(format!("IDL does not inflate: {e}")))?;
    let idl: Value = serde_json::from_slice(&json_bytes)
        .map_err(|e| RecordError::Invalid(format!("IDL is not JSON: {e}")))?;
    let mut writer = Writer::new();
    let out = PathBuf::from(out_dir);
    let file = format!("{name}.idl.json");
    let hash = writer.write(&out.join(&file), &pretty(&idl))?;
    let manifest_path = out.join("idl-manifest.json");
    let mut manifest: Value = fs::read(&manifest_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({"kind": "anchor-idl", "entries": []}));
    let entries = manifest["entries"]
        .as_array_mut()
        .ok_or_else(|| RecordError::Invalid("manifest entries is not an array".to_owned()))?;
    entries.retain(|e| e["name"] != json!(name));
    entries.push(json!({
        "name": name,
        "file": file,
        "program_id": program_id,
        "idl_account": address,
        "endpoint": rpc.endpoint(),
        "context_slot": result["context"]["slot"],
        "recorded_unix": now_unix(),
        "blake3": hash,
    }));
    writer.write(&manifest_path, &pretty(&manifest))?;
    println!("recorded {file} from {address}");
    Ok(())
}

fn dump_program(rpc: &Rpc, out_dir: &str, name: &str, program_id: &str) -> Result<(), RecordError> {
    const LOADER_V3: &str = "BPFLoaderUpgradeab1e11111111111111111111111";
    const HEADER: usize = 4 + 8 + 1 + 32;
    let mut writer = Writer::new();
    let account = |address: &str| -> Result<(Value, Vec<u8>), RecordError> {
        let result = rpc.call(
            "getAccountInfo",
            json!([address, {"encoding": "base64", "commitment": "finalized"}]),
        )?;
        let value = result["value"].clone();
        if value.is_null() {
            return Err(RecordError::Invalid(format!("{address} does not exist")));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value["data"][0].as_str().unwrap_or_default())
            .map_err(|_| RecordError::Invalid(format!("{address}: data is not base64")))?;
        Ok((
            json!({"slot": result["context"]["slot"], "owner": value["owner"]}),
            bytes,
        ))
    };

    let (program_info, program) = account(program_id)?;
    if program_info["owner"] != json!(LOADER_V3) {
        return Err(RecordError::Invalid(format!(
            "{program_id} is owned by {}, not the upgradeable loader",
            program_info["owner"]
        )));
    }
    if program.len() != 36 || program[..4] != 2u32.to_le_bytes() {
        return Err(RecordError::Invalid(format!(
            "{program_id} is not a loader-v3 Program account"
        )));
    }
    let programdata = bs58::encode(&program[4..36]).into_string();
    let (data_info, data) = account(&programdata)?;
    if data.len() < HEADER || data[..4] != 3u32.to_le_bytes() {
        return Err(RecordError::Invalid(format!(
            "{programdata} is not a ProgramData account"
        )));
    }
    let mut slot_bytes = [0u8; 8];
    slot_bytes.copy_from_slice(&data[4..12]);
    let deploy_slot = u64::from_le_bytes(slot_bytes);
    let elf = &data[HEADER..];
    if elf.get(..4) != Some(b"\x7fELF".as_slice()) {
        return Err(RecordError::Invalid(format!(
            "{programdata} does not hold an ELF"
        )));
    }
    // A program-data account is allocated larger than the program, so its
    // tail is zero padding. Trim to the end of the ELF's section-header
    // table, the last structure in a linked Solana program, rather than
    // storing megabytes of zeroes; the loader reads the same bytes.
    let elf = trim_elf(elf)?;

    let out = PathBuf::from(out_dir);
    let file = format!("{name}.so");
    let hash = writer.write(&out.join(&file), elf)?;
    let manifest_path = out.join("manifest.json");
    let mut manifest: Value = fs::read(&manifest_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({"kind": "programs", "entries": []}));
    let entries = manifest["entries"]
        .as_array_mut()
        .ok_or_else(|| RecordError::Invalid("manifest entries is not an array".to_owned()))?;
    entries.retain(|e| e["name"] != json!(name));
    entries.push(json!({
        "name": name,
        "file": file,
        "program_id": program_id,
        "programdata": programdata,
        "last_deploy_slot": deploy_slot,
        "fetched_at_slot": data_info["slot"],
        "bytes": elf.len(),
        "programdata_bytes": data.len() - HEADER,
        "trimmed": "to the end of the ELF section-header table; the rest of the program-data account is zero padding",
        "blake3": hash,
        "endpoint": rpc.endpoint(),
        "method": "getAccountInfo(program) -> getAccountInfo(programdata), 45-byte loader-v3 header stripped",
        "recorded_at_unix": now_unix(),
    }));
    writer.write(&manifest_path, &pretty(&manifest))?;
    eprintln!(
        "dumped {name}: {} bytes, deployed at slot {deploy_slot}",
        elf.len()
    );
    Ok(())
}
