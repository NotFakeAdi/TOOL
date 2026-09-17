//! Wire decoding for the three transaction formats live on mainnet.
//!
//! - **legacy**: `shortvec(signatures)`, message = header, `shortvec(keys)`,
//!   blockhash, `shortvec(instructions)`.
//! - **v0**: as legacy, with a `0x80` prefix on the message and address
//!   lookup tables appended.
//! - **v1** (SIMD-0385): message first with a `0x81` prefix, a config mask
//!   and config values instead of lookup tables, `u8` counts, fixed-size
//!   instruction headers, then a fixed array of signatures sized by the
//!   header.
//!
//! The formats were read from the `solana-message` 5.0.0 and
//! `solana-transaction` 5.0.0 sources, and are verified against real mainnet
//! transactions of every version in `tests/`.
//!
//! Decoding is total: every input is either a transaction or a [`WireError`].
//! Lengths are checked against the remaining input before any allocation, so
//! a hostile length prefix cannot request memory the input could not back.

use thiserror::Error;
use tool_types::{Pubkey, Signature};

/// Why bytes are not a transaction.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum WireError {
    /// The input ended before a field was complete.
    #[error("truncated while reading {0}")]
    Truncated(&'static str),
    /// A compact-u16 length was malformed.
    #[error("malformed compact length while reading {0}")]
    BadShortVec(&'static str),
    /// A message version this decoder does not know.
    #[error("unsupported message version prefix 0x{0:02x}")]
    UnsupportedVersion(u8),
    /// Bytes remained after the transaction.
    #[error("{0} trailing bytes after the transaction")]
    TrailingBytes(usize),
    /// A count or length does not fit the field its format provides.
    #[error("{0} is too large for its field")]
    TooLarge(&'static str),
    /// A v1 config mask with bits this decoder does not know.
    #[error("v1 config mask 0x{0:08x} has unknown or malformed bits")]
    BadConfigMask(u32),
    /// The header is inconsistent with the account list.
    #[error("message header is inconsistent: {0}")]
    BadHeader(&'static str),
}

/// Message format version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageVersion {
    /// Pre-versioning format.
    Legacy,
    /// Address lookup tables.
    V0,
    /// SIMD-0385.
    V1,
}

/// The three header counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct MessageHeader {
    /// Signatures required; the first this-many keys sign.
    pub num_required_signatures: u8,
    /// Of the signers, how many are read-only (they come last).
    pub num_readonly_signed: u8,
    /// Of the non-signers, how many are read-only (they come last).
    pub num_readonly_unsigned: u8,
}

/// An instruction referencing accounts by index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledInstruction {
    /// Index of the program id in the resolved key list.
    pub program_id_index: u8,
    /// Indices of the accounts, in order.
    pub accounts: Vec<u8>,
    /// Instruction data.
    pub data: Vec<u8>,
}

/// A v0 address lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressTableLookup {
    /// The lookup table account.
    pub table: Pubkey,
    /// Indices loaded as writable.
    pub writable_indexes: Vec<u8>,
    /// Indices loaded as read-only.
    pub readonly_indexes: Vec<u8>,
}

/// The v1 inline configuration, kept opaque.
///
/// Its fields are fee and budget parameters, which belong to the transaction
/// format layer (ADR-027). Nothing in adapter work needs them, so they are
/// preserved as the mask and value bytes rather than interpreted here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V1Config {
    /// Which values are present.
    pub mask: u32,
    /// The present values, in mask order, little-endian.
    pub values: Vec<u8>,
}

/// Known v1 mask bits: an 8-byte value on bits 0–1 (both set or neither),
/// and 4-byte values on bits 2, 3 and 4.
const V1_KNOWN_BITS: u32 = 0b1_1111;
const V1_PAIRED_BITS: u32 = 0b11;

impl V1Config {
    /// Byte length of the values the mask declares.
    ///
    /// # Errors
    /// [`WireError::BadConfigMask`] for unknown bits or a half-set pair.
    pub const fn values_len(mask: u32) -> Result<usize, WireError> {
        if mask & !V1_KNOWN_BITS != 0 {
            return Err(WireError::BadConfigMask(mask));
        }
        let paired = mask & V1_PAIRED_BITS;
        if paired != 0 && paired != V1_PAIRED_BITS {
            return Err(WireError::BadConfigMask(mask));
        }
        let mut len = 0;
        if paired == V1_PAIRED_BITS {
            len += 8;
        }
        let mut bit = 2;
        while bit <= 4 {
            if mask & (1 << bit) != 0 {
                len += 4;
            }
            bit += 1;
        }
        Ok(len)
    }
}

/// A decoded transaction, before lookup tables are resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireTransaction {
    /// Format version.
    pub version: MessageVersion,
    /// Signatures, fee payer first.
    pub signatures: Vec<Signature>,
    /// Header counts.
    pub header: MessageHeader,
    /// Static account keys.
    pub static_keys: Vec<Pubkey>,
    /// Recent blockhash (the v1 "lifetime specifier").
    pub recent_blockhash: [u8; 32],
    /// Top-level instructions.
    pub instructions: Vec<CompiledInstruction>,
    /// v0 lookups; empty otherwise.
    pub lookups: Vec<AddressTableLookup>,
    /// v1 configuration; `None` otherwise.
    pub v1_config: Option<V1Config>,
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    const fn remaining(&self) -> usize {
        self.bytes.len() - self.at
    }

    fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], WireError> {
        if len > self.remaining() {
            return Err(WireError::Truncated(what));
        }
        let slice = &self.bytes[self.at..self.at + len];
        self.at += len;
        Ok(slice)
    }

    fn u8(&mut self, what: &'static str) -> Result<u8, WireError> {
        Ok(self.take(1, what)?[0])
    }

    fn u16_le(&mut self, what: &'static str) -> Result<u16, WireError> {
        let b = self.take(2, what)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32_le(&mut self, what: &'static str) -> Result<u32, WireError> {
        let b = self.take(4, what)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn array32(&mut self, what: &'static str) -> Result<[u8; 32], WireError> {
        let mut out = [0u8; 32];
        out.copy_from_slice(self.take(32, what)?);
        Ok(out)
    }

    /// Compact-u16: up to three bytes, seven bits each, canonical.
    fn shortvec(&mut self, what: &'static str) -> Result<usize, WireError> {
        let mut value: usize = 0;
        for i in 0..3 {
            let byte = self.u8(what)?;
            value |= usize::from(byte & 0x7f) << (7 * i);
            if byte & 0x80 == 0 {
                // Reject non-canonical encodings (a zero continuation byte)
                // and values above u16, as the runtime does.
                if i > 0 && byte == 0 {
                    return Err(WireError::BadShortVec(what));
                }
                if value > usize::from(u16::MAX) {
                    return Err(WireError::BadShortVec(what));
                }
                return Ok(value);
            }
            if i == 2 {
                return Err(WireError::BadShortVec(what));
            }
        }
        Err(WireError::BadShortVec(what))
    }

    /// A count of `item_len`-byte items, checked against remaining input
    /// before anything is allocated.
    fn counted(
        &mut self,
        count: usize,
        item_len: usize,
        what: &'static str,
    ) -> Result<(), WireError> {
        match count.checked_mul(item_len) {
            Some(total) if total <= self.remaining() => Ok(()),
            _ => Err(WireError::Truncated(what)),
        }
    }

    fn keys(&mut self, count: usize, what: &'static str) -> Result<Vec<Pubkey>, WireError> {
        self.counted(count, 32, what)?;
        (0..count)
            .map(|_| self.array32(what).map(Pubkey::new))
            .collect()
    }

    fn signatures(&mut self, count: usize) -> Result<Vec<Signature>, WireError> {
        self.counted(count, 64, "signatures")?;
        (0..count)
            .map(|_| {
                let mut sig = [0u8; 64];
                sig.copy_from_slice(self.take(64, "signatures")?);
                Ok(Signature::new(sig))
            })
            .collect()
    }
}

const VERSION_PREFIX: u8 = 0x80;

/// Decode one transaction from its wire bytes.
///
/// # Errors
/// A [`WireError`] describing the first problem found.
pub fn decode(bytes: &[u8]) -> Result<WireTransaction, WireError> {
    let first = *bytes.first().ok_or(WireError::Truncated("first byte"))?;
    let tx = if first & VERSION_PREFIX == 0 {
        decode_legacy_or_v0(bytes)?
    } else if first == VERSION_PREFIX | 1 {
        decode_v1(bytes)?
    } else {
        return Err(WireError::UnsupportedVersion(first));
    };
    check_header(&tx)?;
    Ok(tx)
}

fn check_header(tx: &WireTransaction) -> Result<(), WireError> {
    let header = tx.header;
    let signers = usize::from(header.num_required_signatures);
    if signers == 0 {
        return Err(WireError::BadHeader("no signatures required"));
    }
    if header.num_readonly_signed >= header.num_required_signatures {
        return Err(WireError::BadHeader("fee payer must be a writable signer"));
    }
    if tx.signatures.len() != signers {
        return Err(WireError::BadHeader("signature count differs from header"));
    }
    if signers + usize::from(header.num_readonly_unsigned) > tx.static_keys.len() {
        return Err(WireError::BadHeader(
            "more signers and read-only accounts than keys",
        ));
    }
    Ok(())
}

fn decode_legacy_or_v0(bytes: &[u8]) -> Result<WireTransaction, WireError> {
    let mut r = Reader::new(bytes);
    let signature_count = r.shortvec("signature count")?;
    let signatures = r.signatures(signature_count)?;

    let prefix = *r.bytes.get(r.at).ok_or(WireError::Truncated("message"))?;
    let version = if prefix & VERSION_PREFIX == 0 {
        MessageVersion::Legacy
    } else if prefix == VERSION_PREFIX {
        r.u8("version")?;
        MessageVersion::V0
    } else {
        return Err(WireError::UnsupportedVersion(prefix));
    };

    let header = MessageHeader {
        num_required_signatures: r.u8("header")?,
        num_readonly_signed: r.u8("header")?,
        num_readonly_unsigned: r.u8("header")?,
    };
    let key_count = r.shortvec("key count")?;
    let static_keys = r.keys(key_count, "account keys")?;
    let recent_blockhash = r.array32("recent blockhash")?;

    let instruction_count = r.shortvec("instruction count")?;
    // Each instruction is at least three bytes.
    r.counted(instruction_count, 3, "instructions")?;
    let mut instructions = Vec::with_capacity(instruction_count);
    for _ in 0..instruction_count {
        let program_id_index = r.u8("program id index")?;
        let account_count = r.shortvec("instruction account count")?;
        let accounts = r.take(account_count, "instruction accounts")?.to_vec();
        let data_len = r.shortvec("instruction data length")?;
        let data = r.take(data_len, "instruction data")?.to_vec();
        instructions.push(CompiledInstruction {
            program_id_index,
            accounts,
            data,
        });
    }

    let mut lookups = Vec::new();
    if version == MessageVersion::V0 {
        let lookup_count = r.shortvec("lookup count")?;
        r.counted(lookup_count, 34, "lookups")?;
        for _ in 0..lookup_count {
            let table = Pubkey::new(r.array32("lookup table")?);
            let writable_len = r.shortvec("lookup writable count")?;
            let writable_indexes = r.take(writable_len, "lookup writable")?.to_vec();
            let readonly_len = r.shortvec("lookup readonly count")?;
            let readonly_indexes = r.take(readonly_len, "lookup readonly")?.to_vec();
            lookups.push(AddressTableLookup {
                table,
                writable_indexes,
                readonly_indexes,
            });
        }
    }

    if r.remaining() != 0 {
        return Err(WireError::TrailingBytes(r.remaining()));
    }
    Ok(WireTransaction {
        version,
        signatures,
        header,
        static_keys,
        recent_blockhash,
        instructions,
        lookups,
        v1_config: None,
    })
}

fn decode_v1(bytes: &[u8]) -> Result<WireTransaction, WireError> {
    let mut r = Reader::new(bytes);
    r.u8("version")?;
    let header = MessageHeader {
        num_required_signatures: r.u8("header")?,
        num_readonly_signed: r.u8("header")?,
        num_readonly_unsigned: r.u8("header")?,
    };
    let mask = r.u32_le("config mask")?;
    let values_len = V1Config::values_len(mask)?;
    let recent_blockhash = r.array32("lifetime specifier")?;
    let instruction_count = usize::from(r.u8("instruction count")?);
    let key_count = usize::from(r.u8("address count")?);
    let static_keys = r.keys(key_count, "addresses")?;
    let values = r.take(values_len, "config values")?.to_vec();

    r.counted(instruction_count, 4, "instruction headers")?;
    let mut headers = Vec::with_capacity(instruction_count);
    for _ in 0..instruction_count {
        let program_id_index = r.u8("instruction header")?;
        let account_count = usize::from(r.u8("instruction header")?);
        let data_len = usize::from(r.u16_le("instruction header")?);
        headers.push((program_id_index, account_count, data_len));
    }
    let mut instructions = Vec::with_capacity(instruction_count);
    for (program_id_index, account_count, data_len) in headers {
        let accounts = r.take(account_count, "instruction accounts")?.to_vec();
        let data = r.take(data_len, "instruction data")?.to_vec();
        instructions.push(CompiledInstruction {
            program_id_index,
            accounts,
            data,
        });
    }
    let signatures = r.signatures(usize::from(header.num_required_signatures))?;
    if r.remaining() != 0 {
        return Err(WireError::TrailingBytes(r.remaining()));
    }
    Ok(WireTransaction {
        version: MessageVersion::V1,
        signatures,
        header,
        static_keys,
        recent_blockhash,
        instructions,
        lookups: Vec::new(),
        v1_config: Some(V1Config { mask, values }),
    })
}

fn push_shortvec(out: &mut Vec<u8>, len: usize, what: &'static str) -> Result<(), WireError> {
    let mut value = u16::try_from(len).map_err(|_| WireError::TooLarge(what))?;
    loop {
        let byte = u8::try_from(value & 0x7f).unwrap_or(0);
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return Ok(());
        }
        out.push(byte | 0x80);
    }
}

fn small(len: usize, what: &'static str) -> Result<u8, WireError> {
    u8::try_from(len).map_err(|_| WireError::TooLarge(what))
}

fn push_header(out: &mut Vec<u8>, header: &MessageHeader) {
    out.extend_from_slice(&[
        header.num_required_signatures,
        header.num_readonly_signed,
        header.num_readonly_unsigned,
    ]);
}

/// The bytes a signature commits to: the message without its signatures.
///
/// Legacy and v0 messages follow the signatures; v1 messages precede them.
/// Building and verifying share this one definition of what gets signed.
///
/// # Errors
/// [`WireError::TooLarge`] when a count does not fit its field, or
/// [`WireError::BadConfigMask`] for an invalid v1 configuration.
pub fn message_bytes(tx: &WireTransaction) -> Result<Vec<u8>, WireError> {
    let mut out = Vec::with_capacity(512);
    match tx.version {
        MessageVersion::Legacy | MessageVersion::V0 => {
            if tx.version == MessageVersion::V0 {
                out.push(VERSION_PREFIX);
            } else if !tx.lookups.is_empty() {
                return Err(WireError::TooLarge("lookups on a legacy message"));
            }
            push_header(&mut out, &tx.header);
            push_shortvec(&mut out, tx.static_keys.len(), "account keys")?;
            for key in &tx.static_keys {
                out.extend_from_slice(key.as_bytes());
            }
            out.extend_from_slice(&tx.recent_blockhash);
            push_shortvec(&mut out, tx.instructions.len(), "instructions")?;
            for ix in &tx.instructions {
                out.push(ix.program_id_index);
                push_shortvec(&mut out, ix.accounts.len(), "instruction accounts")?;
                out.extend_from_slice(&ix.accounts);
                push_shortvec(&mut out, ix.data.len(), "instruction data")?;
                out.extend_from_slice(&ix.data);
            }
            if tx.version == MessageVersion::V0 {
                push_shortvec(&mut out, tx.lookups.len(), "lookups")?;
                for lookup in &tx.lookups {
                    out.extend_from_slice(lookup.table.as_bytes());
                    push_shortvec(&mut out, lookup.writable_indexes.len(), "lookup writable")?;
                    out.extend_from_slice(&lookup.writable_indexes);
                    push_shortvec(&mut out, lookup.readonly_indexes.len(), "lookup readonly")?;
                    out.extend_from_slice(&lookup.readonly_indexes);
                }
            }
        }
        MessageVersion::V1 => {
            if !tx.lookups.is_empty() {
                return Err(WireError::TooLarge("lookups on a v1 message"));
            }
            let (mask, values): (u32, &[u8]) = tx
                .v1_config
                .as_ref()
                .map_or((0, &[][..]), |c| (c.mask, c.values.as_slice()));
            if V1Config::values_len(mask)? != values.len() {
                return Err(WireError::BadConfigMask(mask));
            }
            out.push(VERSION_PREFIX | 1);
            push_header(&mut out, &tx.header);
            out.extend_from_slice(&mask.to_le_bytes());
            out.extend_from_slice(&tx.recent_blockhash);
            out.push(small(tx.instructions.len(), "v1 instructions")?);
            out.push(small(tx.static_keys.len(), "v1 addresses")?);
            for key in &tx.static_keys {
                out.extend_from_slice(key.as_bytes());
            }
            out.extend_from_slice(values);
            for ix in &tx.instructions {
                out.push(ix.program_id_index);
                out.push(small(ix.accounts.len(), "v1 instruction accounts")?);
                let data_len = u16::try_from(ix.data.len())
                    .map_err(|_| WireError::TooLarge("v1 instruction data"))?;
                out.extend_from_slice(&data_len.to_le_bytes());
            }
            for ix in &tx.instructions {
                out.extend_from_slice(&ix.accounts);
                out.extend_from_slice(&ix.data);
            }
        }
    }
    Ok(out)
}

/// Encode a transaction to its wire bytes: the inverse of [`decode`].
///
/// # Errors
/// As [`message_bytes`], and [`WireError::TooLarge`] when the number of
/// signatures differs from the header's.
pub fn encode(tx: &WireTransaction) -> Result<Vec<u8>, WireError> {
    if tx.signatures.len() != usize::from(tx.header.num_required_signatures) {
        return Err(WireError::TooLarge(
            "signature count differs from the header",
        ));
    }
    let message = message_bytes(tx)?;
    let mut out = Vec::with_capacity(message.len() + 3 + 64 * tx.signatures.len());
    if tx.version == MessageVersion::V1 {
        out.extend_from_slice(&message);
        for signature in &tx.signatures {
            out.extend_from_slice(signature.as_bytes());
        }
    } else {
        push_shortvec(&mut out, tx.signatures.len(), "signatures")?;
        for signature in &tx.signatures {
            out.extend_from_slice(signature.as_bytes());
        }
        out.extend_from_slice(&message);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn encoding_inverts_decoding_on_the_hand_built_layouts() {
        for bytes in [legacy_bytes(), v1_bytes()] {
            assert_eq!(encode(&decode(&bytes).unwrap()).unwrap(), bytes);
        }
    }

    proptest! {
        /// Anything the decoder accepts, the encoder reproduces exactly.
        #[test]
        fn accepted_bytes_re_encode_identically(bytes in proptest::collection::vec(any::<u8>(), 0..400)) {
            if let Ok(tx) = decode(&bytes) {
                prop_assert_eq!(encode(&tx).unwrap(), bytes);
            }
        }
    }

    fn legacy_bytes() -> Vec<u8> {
        let mut out = vec![1u8];
        out.extend_from_slice(&[7u8; 64]);
        out.extend_from_slice(&[1, 0, 1]); // header
        out.push(2); // keys
        out.extend_from_slice(&[1u8; 32]);
        out.extend_from_slice(&[2u8; 32]);
        out.extend_from_slice(&[9u8; 32]); // blockhash
        out.push(1); // instructions
        out.push(1); // program index
        out.push(1);
        out.push(0); // accounts [0]
        out.push(2);
        out.extend_from_slice(&[0xde, 0xad]);
        out
    }

    /// The exact byte layout from the `solana-message` 5.0.0
    /// `byte_layout_with_config` test, followed by one signature.
    fn v1_bytes() -> Vec<u8> {
        let mut out = vec![0x81, 1, 0, 0];
        out.extend_from_slice(&7u32.to_le_bytes());
        out.extend_from_slice(&[0xbb; 32]);
        out.push(1); // instructions
        out.push(2); // addresses
        out.extend_from_slice(&[1u8; 32]);
        out.extend_from_slice(&[2u8; 32]);
        out.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        out.extend_from_slice(&0x1122_3344u32.to_le_bytes());
        out.extend_from_slice(&[1, 0, 0, 0]); // header: program 1, 0 accounts, 0 data
        out.extend_from_slice(&[5u8; 64]);
        out
    }

    #[test]
    fn a_legacy_transaction_decodes() {
        let tx = decode(&legacy_bytes()).unwrap();
        assert_eq!(tx.version, MessageVersion::Legacy);
        assert_eq!(tx.static_keys.len(), 2);
        assert_eq!(tx.instructions[0].data, vec![0xde, 0xad]);
        assert!(tx.lookups.is_empty());
    }

    #[test]
    fn the_upstream_v1_byte_layout_decodes() {
        let tx = decode(&v1_bytes()).unwrap();
        assert_eq!(tx.version, MessageVersion::V1);
        assert_eq!(tx.recent_blockhash, [0xbb; 32]);
        assert_eq!(
            tx.static_keys,
            vec![Pubkey::new([1; 32]), Pubkey::new([2; 32])]
        );
        let config = tx.v1_config.unwrap();
        assert_eq!(config.mask, 7);
        assert_eq!(config.values.len(), 12);
        assert_eq!(tx.signatures, vec![Signature::new([5; 64])]);
    }

    #[test]
    fn v1_masks_follow_upstream_rules() {
        assert_eq!(V1Config::values_len(0), Ok(0));
        assert_eq!(V1Config::values_len(0b11), Ok(8));
        assert_eq!(V1Config::values_len(0b11111), Ok(20));
        assert!(V1Config::values_len(0b01).is_err(), "half a pair");
        assert!(V1Config::values_len(0b10).is_err(), "half a pair");
        assert!(V1Config::values_len(0b100000).is_err(), "unknown bit");
    }

    #[test]
    fn every_truncation_is_an_error_not_a_panic() {
        for bytes in [legacy_bytes(), v1_bytes()] {
            for len in 0..bytes.len() {
                assert!(
                    decode(&bytes[..len]).is_err(),
                    "prefix of length {len} decoded"
                );
            }
        }
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut bytes = legacy_bytes();
        bytes.push(0);
        assert_eq!(decode(&bytes), Err(WireError::TrailingBytes(1)));
    }

    #[test]
    fn a_huge_length_prefix_does_not_allocate() {
        // Key count re-encoded as 65535 (0xff 0xff 0x03) with only two keys
        // of input behind it: must fail on the length check, before
        // allocating 65535 keys.
        let mut bytes = legacy_bytes();
        bytes.splice(68..69, [0xff, 0xff, 0x03]);
        assert_eq!(decode(&bytes), Err(WireError::Truncated("account keys")));
    }

    #[test]
    fn non_canonical_shortvec_is_rejected() {
        // The key count (2) at offset 1 + 64 + 3, re-encoded in two bytes.
        let mut bytes = legacy_bytes();
        bytes.splice(68..69, [0x82, 0x00]);
        assert_eq!(decode(&bytes), Err(WireError::BadShortVec("key count")));
    }

    #[test]
    fn unknown_versions_are_rejected() {
        let mut bytes = v1_bytes();
        bytes[0] = 0x82;
        assert_eq!(decode(&bytes), Err(WireError::UnsupportedVersion(0x82)));
    }

    #[test]
    fn inconsistent_headers_are_rejected() {
        let mut bytes = legacy_bytes();
        bytes[65] = 0; // num_required_signatures
        assert!(matches!(decode(&bytes), Err(WireError::BadHeader(_))));
    }

    proptest! {
        #[test]
        fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..2048)) {
            let _ = decode(&bytes);
        }

        #[test]
        fn corrupting_one_byte_never_panics(index in 0usize..300, value in any::<u8>()) {
            for mut bytes in [legacy_bytes(), v1_bytes()] {
                let i = index % bytes.len();
                bytes[i] = value;
                let _ = decode(&bytes);
            }
        }
    }
}
