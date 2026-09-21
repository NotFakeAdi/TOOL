//! A LiteSVM harness that runs adapter-built instructions against programs
//! dumped from mainnet, on accounts recorded from mainnet.
//!
//! Nothing here touches a network or a real key. Signature verification is
//! switched off and transactions carry a zero signature, so no signing takes
//! place at all: the VM executes the message as given.

#![allow(dead_code, reason = "each protocol test uses a different subset")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use litesvm::LiteSVM;
use litesvm::types::TransactionResult;
use serde_json::Value;
use solana_account::Account;
use solana_address::Address;
use solana_clock::Clock;
use solana_instruction::{AccountMeta as SolanaAccountMeta, Instruction as SolanaInstruction};
use solana_message::Message;
use solana_message::compiled_instruction::CompiledInstruction as SolCompiled;
use solana_message::v0::{Message as V0Message, MessageAddressTableLookup};
use solana_message::{Hash, MessageHeader, VersionedMessage};
use solana_rent::Rent;
use solana_transaction::Transaction;
use solana_transaction::versioned::VersionedTransaction;
use tool_adapters::{Instruction, LockSet};
use tool_chain_tx::wire::{self, MessageVersion};
use tool_types::Pubkey;

/// SPL Token account length.
const TOKEN_ACCOUNT_LEN: usize = 165;

/// Mainnet slots per epoch.
const SLOTS_PER_EPOCH: u64 = 432_000;

/// Mainnet's rent rate, in lamports per byte.
///
/// Since SIMD-0194 the rent-exempt minimum is `(128 + data_len) ×
/// lamports_per_byte`. This value is derived from observed chain behaviour
/// rather than assumed: a recorded pump.fun buy topped a newly created
/// zero-byte creator vault up to 650_240 lamports, so
/// `650_240 / 128 = 5_080`. The SDK's default is 6_960, under which accounts
/// recorded from mainnet look under-funded and the programs' rent-exemption
/// constraints fail.
pub const LAMPORTS_PER_BYTE: u64 = 5_080;

/// The rent-exempt minimum of a zero-byte account on mainnet, as observed.
pub const OBSERVED_ZERO_BYTE_MINIMUM: u64 = 650_240;

/// Mainnet's rent parameters.
#[must_use]
pub fn mainnet_rent() -> Rent {
    #[allow(deprecated, reason = "the field is how the sysvar is encoded")]
    let rent = Rent {
        lamports_per_byte: LAMPORTS_PER_BYTE,
        // SIMD-0194 encodes the (now meaningless) threshold as 1.0.
        exemption_threshold: 1.0f64.to_le_bytes(),
        burn_percent: 0,
    };
    assert_eq!(
        rent.minimum_balance(0),
        OBSERVED_ZERO_BYTE_MINIMUM,
        "the rent parameters must reproduce the minimum observed on chain"
    );
    rent
}

/// The wall-clock time the VM runs at: a fixed point past every recorded
/// pool's `open_time`, so pools are tradable without making the tests depend
/// on the machine's clock. (1 January 2033.)
pub const VM_UNIX_TIMESTAMP: i64 = 1_988_150_400;

/// Loaders that own program accounts; those are installed from the dumps,
/// not from the snapshot.
fn is_loader(owner: &Pubkey) -> bool {
    [
        "BPFLoaderUpgradeab1e11111111111111111111111",
        "BPFLoader2111111111111111111111111111111111",
        "NativeLoader1111111111111111111111111111111",
    ]
    .iter()
    .any(|id| tool_chain_tx::pubkey_from_base58(id).is_ok_and(|key| key == *owner))
}

pub fn fixtures_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures")
}

pub fn to_address(key: &Pubkey) -> Address {
    Address::new_from_array(*key.as_bytes())
}

pub fn to_pubkey(address: &Address) -> Pubkey {
    Pubkey::new(address.to_bytes())
}

/// A recorded account, as stored in an `accounts` fixture.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub pubkey: Pubkey,
    pub owner: Pubkey,
    pub lamports: u64,
    pub data: Vec<u8>,
}

/// The accounts of one recorded snapshot, with the slot they share.
pub struct Snapshot {
    pub context_slot: u64,
    pub accounts: BTreeMap<Pubkey, Recorded>,
}

impl Snapshot {
    /// Load `fixtures/mainnet/<protocol>/litesvm/snapshot.json`, verifying
    /// each account's recorded hash.
    ///
    /// # Panics
    /// On a missing file, a bad hash, or an address that does not parse.
    pub fn load(protocol: &str) -> Self {
        Self::load_file(protocol, "snapshot.json")
    }

    /// Load `fixtures/mainnet/<protocol>/litesvm/<file>`, as [`Self::load`].
    ///
    /// # Panics
    /// As [`Self::load`].
    pub fn load_file(protocol: &str, file: &str) -> Self {
        let path = fixtures_root()
            .join("mainnet")
            .join(protocol)
            .join("litesvm")
            .join(file);
        let doc: Value = serde_json::from_slice(
            &fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())),
        )
        .unwrap();
        let context_slot = doc["context_slot"].as_u64().expect("context slot");
        let mut accounts = BTreeMap::new();
        for account in doc["accounts"].as_array().expect("accounts") {
            if !account["exists"].as_bool().unwrap_or(false) {
                continue;
            }
            let pubkey =
                tool_chain_tx::pubkey_from_base58(account["pubkey"].as_str().unwrap()).unwrap();
            let data = base64::engine::general_purpose::STANDARD
                .decode(account["data_base64"].as_str().unwrap())
                .unwrap();
            assert_eq!(
                blake3::hash(&data).to_hex().to_string().as_str(),
                account["data_blake3"].as_str().unwrap(),
                "{} does not match its recorded hash",
                account["pubkey"]
            );
            accounts.insert(
                pubkey,
                Recorded {
                    pubkey,
                    owner: tool_chain_tx::pubkey_from_base58(account["owner"].as_str().unwrap())
                        .unwrap(),
                    lamports: account["lamports"].as_u64().unwrap_or_default(),
                    data,
                },
            );
        }
        assert!(!accounts.is_empty(), "snapshot for {protocol} is empty");
        Self {
            context_slot,
            accounts,
        }
    }

    pub fn get(&self, key: &Pubkey) -> &Recorded {
        self.accounts.get(key).unwrap_or_else(|| {
            panic!(
                "{} is not in the snapshot",
                tool_chain_tx::pubkey_to_base58(key)
            )
        })
    }

    /// The only account in the snapshot owned by `program` that decodes with
    /// `decode`, panicking unless there is exactly one.
    pub fn sole<T>(&self, program: &Pubkey, decode: impl Fn(&[u8]) -> Option<T>) -> (Pubkey, T) {
        let mut found: Vec<(Pubkey, T)> = self
            .accounts
            .values()
            .filter(|a| a.owner == *program)
            .filter_map(|a| decode(&a.data).map(|decoded| (a.pubkey, decoded)))
            .collect();
        assert_eq!(
            found.len(),
            1,
            "expected exactly one matching account, found {}",
            found.len()
        );
        found.pop().expect("one")
    }
}

/// The dumped programs, by name.
pub struct Programs {
    entries: Vec<(String, Pubkey, Vec<u8>)>,
}

impl Programs {
    /// Load every dumped program, verifying each file's recorded hash.
    ///
    /// # Panics
    /// On a missing file or a hash mismatch.
    pub fn load() -> Self {
        let dir = fixtures_root().join("programs");
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).expect("program manifest"))
                .unwrap();
        let mut entries = Vec::new();
        for entry in manifest["entries"].as_array().expect("entries") {
            let name = entry["name"].as_str().unwrap().to_owned();
            let program_id =
                tool_chain_tx::pubkey_from_base58(entry["program_id"].as_str().unwrap()).unwrap();
            let bytes = fs::read(dir.join(entry["file"].as_str().unwrap())).expect("program file");
            assert_eq!(
                blake3::hash(&bytes).to_hex().to_string().as_str(),
                entry["blake3"].as_str().unwrap(),
                "{name} does not match its recorded hash"
            );
            entries.push((name, program_id, bytes));
        }
        assert!(!entries.is_empty(), "no programs dumped");
        Self { entries }
    }

    pub fn deploy_slot(name: &str) -> u64 {
        let dir = fixtures_root().join("programs");
        let manifest: Value =
            serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
        manifest["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .and_then(|e| e["last_deploy_slot"].as_u64())
            .expect("deploy slot")
    }
}

/// A VM with the dumped programs and a recorded snapshot installed.
#[derive(Clone)]
pub struct Vm {
    pub svm: LiteSVM,
}

impl Vm {
    /// Build a VM: dumped programs, snapshot accounts, and a clock at the
    /// snapshot's slot so pools whose `open_time` has passed are tradable.
    ///
    /// # Panics
    /// If a program or account cannot be installed.
    pub fn new(snapshot: &Snapshot) -> Self {
        let mut svm = LiteSVM::new()
            .with_sigverify(false)
            .with_blockhash_check(false);
        // Rent first: installing recorded accounts (airdrops included) is
        // checked against the rent in force, and mainnet accounts sit at
        // mainnet's minimum.
        svm.set_sysvar(&mainnet_rent());
        for (name, program_id, bytes) in &Programs::load().entries {
            svm.add_program(to_address(program_id), bytes)
                .unwrap_or_else(|e| panic!("could not install {name}: {e:?}"));
        }
        for account in snapshot.accounts.values() {
            // Programs come from the dumps; a snapshot may also contain the
            // program ids as accounts.
            if is_loader(&account.owner) {
                continue;
            }
            if account.owner == tool_adapters::keys::SYSTEM_PROGRAM && account.data.is_empty() {
                svm.airdrop(&to_address(&account.pubkey), account.lamports)
                    .unwrap_or_else(|e| {
                        panic!(
                            "airdrop to {}: {:?}",
                            tool_chain_tx::pubkey_to_base58(&account.pubkey),
                            e.err
                        )
                    });
                continue;
            }
            svm.set_account(
                to_address(&account.pubkey),
                Account {
                    lamports: account.lamports,
                    data: account.data.clone(),
                    owner: to_address(&account.owner),
                    executable: false,
                    rent_epoch: u64::MAX,
                },
            )
            .expect("set account");
        }
        let epoch = snapshot.context_slot / SLOTS_PER_EPOCH;
        svm.set_sysvar(&Clock {
            slot: snapshot.context_slot,
            epoch_start_timestamp: VM_UNIX_TIMESTAMP,
            epoch,
            leader_schedule_epoch: epoch,
            unix_timestamp: VM_UNIX_TIMESTAMP,
        });
        svm.warp_to_slot(snapshot.context_slot);
        Self { svm }
    }

    /// Write a funded SPL Token account.
    ///
    /// # Panics
    /// If the account cannot be installed.
    pub fn fund_token_account(
        &mut self,
        account: &Pubkey,
        mint: &Pubkey,
        owner: &Pubkey,
        amount: u64,
        token_program: &Pubkey,
        with_transfer_fee_extension: bool,
    ) {
        let mut data = vec![0u8; TOKEN_ACCOUNT_LEN];
        data[0..32].copy_from_slice(mint.as_bytes());
        data[32..64].copy_from_slice(owner.as_bytes());
        data[64..72].copy_from_slice(&amount.to_le_bytes());
        data[108] = 1; // AccountState::Initialized
        if with_transfer_fee_extension {
            // Token-2022 requires a `TransferFeeAmount` extension on accounts
            // of a mint that charges a transfer fee: account type byte, then
            // the TLV entry (type 2, length 8, zero withheld).
            data.push(2);
            data.extend_from_slice(&2u16.to_le_bytes());
            data.extend_from_slice(&8u16.to_le_bytes());
            data.extend_from_slice(&0u64.to_le_bytes());
        }
        // Ask the VM for the rent-exempt minimum rather than hard-coding
        // one: the programs enforce rent exemption on these accounts, and
        // the parameter has changed on mainnet.
        let lamports = self.svm.minimum_balance_for_rent_exemption(data.len());
        self.svm
            .set_account(
                to_address(account),
                Account {
                    lamports,
                    data,
                    owner: to_address(token_program),
                    executable: false,
                    rent_epoch: u64::MAX,
                },
            )
            .expect("set token account");
    }

    /// Token balance of an account, if it is a token account.
    pub fn token_balance(&self, account: &Pubkey) -> Option<u64> {
        let account = self.svm.get_account(&to_address(account))?;
        let bytes = account.data.get(64..72)?;
        Some(u64::from_le_bytes(bytes.try_into().ok()?))
    }

    pub fn lamports(&self, account: &Pubkey) -> u64 {
        self.svm
            .get_balance(&to_address(account))
            .unwrap_or_default()
    }

    /// Fingerprint every account of an instruction: lamports and data hash.
    pub fn fingerprint(&self, keys: &[Pubkey]) -> BTreeMap<Pubkey, (u64, [u8; 32])> {
        keys.iter()
            .map(|key| {
                let account = self.svm.get_account(&to_address(key));
                let lamports = account.as_ref().map_or(0, |a| a.lamports);
                let hash = account
                    .as_ref()
                    .map_or([0u8; 32], |a| *blake3::hash(&a.data).as_bytes());
                (*key, (lamports, hash))
            })
            .collect()
    }

    /// Send one instruction as a transaction from `payer`, unsigned.
    #[allow(
        clippy::result_large_err,
        reason = "returns LiteSVM's own result type unchanged; its size is the library's"
    )]
    pub fn send(&mut self, instruction: &Instruction, payer: &Pubkey) -> TransactionResult {
        let converted = SolanaInstruction {
            program_id: to_address(&instruction.program_id),
            accounts: instruction
                .accounts
                .iter()
                .map(|meta| SolanaAccountMeta {
                    pubkey: to_address(&meta.pubkey),
                    is_signer: meta.is_signer,
                    is_writable: meta.is_writable,
                })
                .collect(),
            data: instruction.data.clone(),
        };
        let message = Message::new(&[converted], Some(&to_address(payer)));
        let tx = Transaction {
            signatures: vec![
                solana_signature::Signature::default();
                message.header.num_required_signatures as usize
            ],
            message,
        };
        self.svm.send_transaction(tx)
    }
}

/// Accounts a transaction actually wrote, by comparing fingerprints.
pub fn changed(
    before: &BTreeMap<Pubkey, (u64, [u8; 32])>,
    after: &BTreeMap<Pubkey, (u64, [u8; 32])>,
) -> Vec<Pubkey> {
    let mut out: Vec<Pubkey> = before
        .iter()
        .filter(|(key, value)| after.get(*key) != Some(*value))
        .map(|(key, _)| *key)
        .collect();
    out.sort();
    out
}

/// Check a lock set against what a transaction wrote: everything written
/// must have been declared writable.
///
/// The fee payer is excluded: it always pays the fee, which the lock set
/// does not model.
pub fn undeclared_writes(lock_set: &LockSet, written: &[Pubkey], payer: &Pubkey) -> Vec<Pubkey> {
    written
        .iter()
        .filter(|key| *key != payer && !lock_set.writable.contains(key))
        .copied()
        .collect()
}

/// The stricter half of lock-set validation: declared-writable accounts
/// the program does not need writable. Every writable account the swap left
/// unchanged is downgraded to read-only on a copy of the pre-swap VM; if the
/// instruction still succeeds, the write lock was broader than required and
/// would contend for nothing.
pub fn unnecessary_writes(
    pre: &Vm,
    instruction: &Instruction,
    payer: &Pubkey,
    written: &[Pubkey],
) -> Vec<Pubkey> {
    let mut out = Vec::new();
    for meta in &instruction.accounts {
        if !meta.is_writable
            || meta.is_signer
            || meta.pubkey == *payer
            || written.contains(&meta.pubkey)
            || out.contains(&meta.pubkey)
        {
            continue;
        }
        let mut vm = pre.clone();
        let mut ix = instruction.clone();
        for a in &mut ix.accounts {
            if a.pubkey == meta.pubkey {
                a.is_writable = false;
            }
        }
        if vm.send(&ix, payer).is_ok() {
            out.push(meta.pubkey);
        }
    }
    out
}

impl tool_market::AccountSource for Snapshot {
    fn account(&self, key: &Pubkey) -> Option<tool_adapters::AccountView<'_>> {
        self.accounts.get(key).map(|a| tool_adapters::AccountView {
            pubkey: a.pubkey,
            owner: a.owner,
            lamports: a.lamports,
            data: &a.data,
            slot: tool_types::Slot(self.context_slot),
        })
    }
}

/// Convert our wire encoding into the SDK's versioned transaction, byte for
/// byte (v0 only; the engine's builder emits v0).
///
/// # Panics
/// On bytes that do not decode or are not v0.
pub fn to_versioned(bytes: &[u8]) -> VersionedTransaction {
    let tx = wire::decode(bytes).unwrap();
    assert_eq!(tx.version, MessageVersion::V0);
    VersionedTransaction {
        signatures: tx
            .signatures
            .iter()
            .map(|s| solana_signature::Signature::from(*s.as_bytes()))
            .collect(),
        message: VersionedMessage::V0(V0Message {
            header: MessageHeader {
                num_required_signatures: tx.header.num_required_signatures,
                num_readonly_signed_accounts: tx.header.num_readonly_signed,
                num_readonly_unsigned_accounts: tx.header.num_readonly_unsigned,
            },
            account_keys: tx.static_keys.iter().map(to_address).collect(),
            recent_blockhash: Hash::new_from_array(tx.recent_blockhash),
            instructions: tx
                .instructions
                .iter()
                .map(|i| SolCompiled {
                    program_id_index: i.program_id_index,
                    accounts: i.accounts.clone(),
                    data: i.data.clone(),
                })
                .collect(),
            address_table_lookups: tx
                .lookups
                .iter()
                .map(|l| MessageAddressTableLookup {
                    account_key: to_address(&l.table),
                    writable_indexes: l.writable_indexes.clone(),
                    readonly_indexes: l.readonly_indexes.clone(),
                })
                .collect(),
        }),
    }
}
