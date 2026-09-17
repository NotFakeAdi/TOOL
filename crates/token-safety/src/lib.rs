//! Token safety: what a mint account says about whether, and how much of, a
//! token can be sold.
//!
//! Shared by every adapter rather than duplicated per protocol
//! (`docs/04-protocol-adapters.md` §1.2). It decodes SPL Token and Token-2022
//! mint accounts, including Token-2022 extensions, and returns a
//! [`SafetyVerdict`]. The verdict is deliberately conservative:
//!
//! - **Blocked**: non-transferable, pausable (whether or not currently
//!   paused — an authority can pause at any time), a transfer hook, or frozen
//!   default account state. `sellable = No`.
//! - **Unknown**: an extension this crate does not interpret, including every
//!   confidential-transfer extension. `sellable = Unknown`, which callers
//!   must treat as `No`.
//! - Otherwise `sellable = Yes`, with informational [`Risk`]s such as a mint
//!   or freeze authority, a permanent delegate, or a transfer fee.
//!
//! Transfer fees are not a block: they are *applied*. [`TransferFee`]
//! reproduces the program's arithmetic so quotes are net of fee.
//!
//! Layouts and extension numbering were read from `spl-token-2022-interface`
//! 3.1.1 and are checked against real mint accounts in the fixture tests.

use thiserror::Error;
use tool_types::Pubkey;

/// SPL Token program, `TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA`.
pub const TOKEN_PROGRAM: Pubkey = Pubkey::new([
    6, 221, 246, 225, 215, 101, 161, 147, 217, 203, 225, 70, 206, 235, 121, 172, 28, 180, 133, 237,
    95, 91, 55, 145, 58, 140, 245, 133, 126, 255, 0, 169,
]);

/// Token-2022 program, `TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb`.
pub const TOKEN_2022_PROGRAM: Pubkey = Pubkey::new([
    6, 221, 246, 225, 238, 117, 143, 222, 24, 66, 93, 188, 228, 108, 205, 218, 182, 26, 252, 77,
    131, 185, 13, 39, 254, 189, 249, 40, 216, 161, 139, 252,
]);

const MINT_LEN: usize = 82;
/// Token-2022 places the account type after padding to the token-account length.
const ACCOUNT_TYPE_OFFSET: usize = 165;
const ACCOUNT_TYPE_MINT: u8 = 1;
const ONE_IN_BASIS_POINTS: u128 = 10_000;

/// Why a mint account could not be decoded.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum MintError {
    /// Not owned by a token program.
    #[error("account is not owned by a token program")]
    NotATokenProgram,
    /// Shorter than a mint.
    #[error("mint data is {0} bytes, shorter than a mint")]
    TooShort(usize),
    /// The mint is not initialized.
    #[error("mint is not initialized")]
    Uninitialized,
    /// A structural problem.
    #[error("malformed mint: {0}")]
    Malformed(&'static str),
}

/// Which token program owns the mint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenProgramKind {
    /// SPL Token.
    Spl,
    /// Token-2022.
    Token2022,
}

/// One transfer-fee schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferFee {
    /// First epoch this schedule applies to.
    pub epoch: u64,
    /// Fee cap, in base units.
    pub maximum_fee: u64,
    /// Rate in basis points.
    pub basis_points: u16,
}

impl TransferFee {
    /// Fee withheld from a transfer of `amount`: `min(ceil(amount × bps /
    /// 10_000), maximum_fee)`, zero when either is zero.
    #[must_use]
    pub fn fee(&self, amount: u64) -> u64 {
        if self.basis_points == 0 || amount == 0 {
            return 0;
        }
        let numerator = u128::from(amount) * u128::from(self.basis_points);
        let raw = numerator.div_ceil(ONE_IN_BASIS_POINTS);
        // raw <= amount, so it fits.
        u64::try_from(raw).map_or(self.maximum_fee, |raw| raw.min(self.maximum_fee))
    }

    /// The smallest gross transfer that nets `post_fee_amount`, mirroring
    /// `calculate_pre_fee_amount`. `None` on overflow.
    #[must_use]
    pub fn pre_fee_amount(&self, post_fee_amount: u64) -> Option<u64> {
        let bps = u128::from(self.basis_points);
        match (bps, post_fee_amount) {
            (0, _) => Some(post_fee_amount),
            (_, 0) => Some(0),
            (ONE_IN_BASIS_POINTS, _) => self.maximum_fee.checked_add(post_fee_amount),
            _ => {
                let numerator = u128::from(post_fee_amount).checked_mul(ONE_IN_BASIS_POINTS)?;
                let denominator = ONE_IN_BASIS_POINTS.checked_sub(bps)?;
                let raw = numerator.checked_add(denominator)?.checked_sub(1)? / denominator;
                if raw.checked_sub(u128::from(post_fee_amount))? >= u128::from(self.maximum_fee) {
                    post_fee_amount.checked_add(self.maximum_fee)
                } else {
                    u64::try_from(raw).ok()
                }
            }
        }
    }
}

/// The transfer-fee extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransferFeeConfig {
    /// Schedule for epochs before `newer.epoch`.
    pub older: TransferFee,
    /// Schedule from `newer.epoch` on.
    pub newer: TransferFee,
}

impl TransferFeeConfig {
    /// The schedule in force at `epoch`.
    #[must_use]
    pub const fn at_epoch(&self, epoch: u64) -> &TransferFee {
        if epoch >= self.newer.epoch {
            &self.newer
        } else {
            &self.older
        }
    }
}

/// Token-2022 extension types, numbered as in `ExtensionType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Extension {
    /// 1
    TransferFeeConfig,
    /// 3
    MintCloseAuthority,
    /// 4
    ConfidentialTransferMint,
    /// 6
    DefaultAccountState,
    /// 9
    NonTransferable,
    /// 10
    InterestBearingConfig,
    /// 12
    PermanentDelegate,
    /// 14
    TransferHook,
    /// 16
    ConfidentialTransferFeeConfig,
    /// 18
    MetadataPointer,
    /// 19
    TokenMetadata,
    /// 20
    GroupPointer,
    /// 21
    TokenGroup,
    /// 22
    GroupMemberPointer,
    /// 23
    TokenGroupMember,
    /// 24
    ConfidentialMintBurn,
    /// 25
    ScaledUiAmount,
    /// 26
    Pausable,
    /// 28
    PermissionedBurn,
    /// A type this crate does not know, or an account-only type on a mint.
    Other(u16),
}

impl Extension {
    const fn from_type(ty: u16) -> Self {
        match ty {
            1 => Self::TransferFeeConfig,
            3 => Self::MintCloseAuthority,
            4 => Self::ConfidentialTransferMint,
            6 => Self::DefaultAccountState,
            9 => Self::NonTransferable,
            10 => Self::InterestBearingConfig,
            12 => Self::PermanentDelegate,
            14 => Self::TransferHook,
            16 => Self::ConfidentialTransferFeeConfig,
            18 => Self::MetadataPointer,
            19 => Self::TokenMetadata,
            20 => Self::GroupPointer,
            21 => Self::TokenGroup,
            22 => Self::GroupMemberPointer,
            23 => Self::TokenGroupMember,
            24 => Self::ConfidentialMintBurn,
            25 => Self::ScaledUiAmount,
            26 => Self::Pausable,
            28 => Self::PermissionedBurn,
            other => Self::Other(other),
        }
    }
}

/// A decoded mint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MintInfo {
    /// Owning program.
    pub program: TokenProgramKind,
    /// Total supply, base units.
    pub supply: u64,
    /// Decimals.
    pub decimals: u8,
    /// Who can mint more.
    pub mint_authority: Option<Pubkey>,
    /// Who can freeze accounts.
    pub freeze_authority: Option<Pubkey>,
    /// Every extension present, in account order.
    pub extensions: Vec<Extension>,
    /// Transfer fee, if configured.
    pub transfer_fee: Option<TransferFeeConfig>,
    /// Transfer-hook program, if set.
    pub transfer_hook_program: Option<Pubkey>,
    /// Permanent delegate, if set.
    pub permanent_delegate: Option<Pubkey>,
    /// Whether new token accounts start frozen.
    pub default_frozen: bool,
    /// `Some(paused)` when the pausable extension is present.
    pub paused: Option<bool>,
}

fn read_coption(data: &[u8], at: usize) -> Result<Option<Pubkey>, MintError> {
    let tag = u32::from_le_bytes(
        data[at..at + 4]
            .try_into()
            .map_err(|_| MintError::Malformed("coption tag"))?,
    );
    let key: [u8; 32] = data[at + 4..at + 36]
        .try_into()
        .map_err(|_| MintError::Malformed("coption key"))?;
    match tag {
        0 => Ok(None),
        1 => Ok(Some(Pubkey::new(key))),
        _ => Err(MintError::Malformed("coption tag is neither 0 nor 1")),
    }
}

/// `MaybeNull<Address>`: all-zero means none.
fn maybe_null(bytes: &[u8]) -> Option<Pubkey> {
    let key: [u8; 32] = bytes.try_into().ok()?;
    (key != [0u8; 32]).then(|| Pubkey::new(key))
}

fn exact<'a>(value: &'a [u8], len: usize, what: &'static str) -> Result<&'a [u8], MintError> {
    if value.len() == len {
        Ok(value)
    } else {
        Err(MintError::Malformed(what))
    }
}

fn transfer_fee_at(value: &[u8], at: usize) -> TransferFee {
    let u64_at = |i: usize| {
        let mut b = [0u8; 8];
        b.copy_from_slice(&value[i..i + 8]);
        u64::from_le_bytes(b)
    };
    TransferFee {
        epoch: u64_at(at),
        maximum_fee: u64_at(at + 8),
        basis_points: u16::from_le_bytes([value[at + 16], value[at + 17]]),
    }
}

/// Decode a mint account.
///
/// # Errors
/// [`MintError`] for anything that is not a well-formed, initialized mint.
pub fn decode_mint(owner: &Pubkey, data: &[u8]) -> Result<MintInfo, MintError> {
    let program = if *owner == TOKEN_PROGRAM {
        TokenProgramKind::Spl
    } else if *owner == TOKEN_2022_PROGRAM {
        TokenProgramKind::Token2022
    } else {
        return Err(MintError::NotATokenProgram);
    };
    if data.len() < MINT_LEN {
        return Err(MintError::TooShort(data.len()));
    }
    let mint_authority = read_coption(data, 0)?;
    let supply = u64::from_le_bytes(
        data[36..44]
            .try_into()
            .map_err(|_| MintError::Malformed("supply"))?,
    );
    let decimals = data[44];
    match data[45] {
        0 => return Err(MintError::Uninitialized),
        1 => {}
        _ => return Err(MintError::Malformed("is_initialized is neither 0 nor 1")),
    }
    let freeze_authority = read_coption(data, 46)?;

    let mut info = MintInfo {
        program,
        supply,
        decimals,
        mint_authority,
        freeze_authority,
        extensions: Vec::new(),
        transfer_fee: None,
        transfer_hook_program: None,
        permanent_delegate: None,
        default_frozen: false,
        paused: None,
    };

    if data.len() == MINT_LEN {
        return Ok(info);
    }
    if program == TokenProgramKind::Spl {
        return Err(MintError::Malformed("SPL Token mint longer than 82 bytes"));
    }
    if data.len() <= ACCOUNT_TYPE_OFFSET {
        return Err(MintError::Malformed(
            "Token-2022 mint too short for extensions",
        ));
    }
    if data[MINT_LEN..ACCOUNT_TYPE_OFFSET].iter().any(|b| *b != 0) {
        return Err(MintError::Malformed(
            "non-zero padding before the account type",
        ));
    }
    if data[ACCOUNT_TYPE_OFFSET] != ACCOUNT_TYPE_MINT {
        return Err(MintError::Malformed("account type is not Mint"));
    }

    let mut at = ACCOUNT_TYPE_OFFSET + 1;
    while at < data.len() {
        if data.len() - at < 4 {
            // Trailing bytes too short for a TLV header must be zero padding.
            if data[at..].iter().all(|b| *b == 0) {
                break;
            }
            return Err(MintError::Malformed("truncated extension header"));
        }
        let ty = u16::from_le_bytes([data[at], data[at + 1]]);
        let len = usize::from(u16::from_le_bytes([data[at + 2], data[at + 3]]));
        if ty == 0 {
            // Uninitialized: the rest of the account is unused space.
            break;
        }
        let start = at + 4;
        let value = data.get(start..start + len).ok_or(MintError::Malformed(
            "extension value runs past the account",
        ))?;
        let extension = Extension::from_type(ty);
        match extension {
            Extension::TransferFeeConfig => {
                let v = exact(value, 108, "TransferFeeConfig is not 108 bytes")?;
                info.transfer_fee = Some(TransferFeeConfig {
                    older: transfer_fee_at(v, 72),
                    newer: transfer_fee_at(v, 90),
                });
            }
            Extension::TransferHook => {
                let v = exact(value, 64, "TransferHook is not 64 bytes")?;
                info.transfer_hook_program = maybe_null(&v[32..64]);
            }
            Extension::PermanentDelegate => {
                let v = exact(value, 32, "PermanentDelegate is not 32 bytes")?;
                info.permanent_delegate = maybe_null(v);
            }
            Extension::DefaultAccountState => {
                let v = exact(value, 1, "DefaultAccountState is not 1 byte")?;
                // AccountState: 0 uninitialized, 1 initialized, 2 frozen.
                info.default_frozen = match v[0] {
                    0 | 1 => false,
                    2 => true,
                    _ => return Err(MintError::Malformed("unknown default account state")),
                };
            }
            Extension::Pausable => {
                let v = exact(value, 33, "Pausable is not 33 bytes")?;
                info.paused = Some(match v[32] {
                    0 => false,
                    1 => true,
                    _ => return Err(MintError::Malformed("paused flag is neither 0 nor 1")),
                });
            }
            Extension::NonTransferable => {
                exact(value, 0, "NonTransferable is not empty")?;
            }
            _ => {}
        }
        info.extensions.push(extension);
        at = start + len;
    }
    Ok(info)
}

/// Yes, no, or unknown — and unknown behaves as no.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tristate {
    /// Known to hold.
    Yes,
    /// Known not to hold.
    No,
    /// Cannot be determined; callers must treat as `No`.
    Unknown,
}

/// Something that stops a token being sold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    /// Non-transferable extension.
    NonTransferable,
    /// Pausable extension; `paused` says whether it is paused now.
    Pausable {
        /// Currently paused.
        paused: bool,
    },
    /// A transfer hook program can reject transfers.
    TransferHook(Pubkey),
    /// New token accounts start frozen.
    DefaultFrozen,
}

/// Something worth knowing that does not stop a sale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Risk {
    /// Supply can still be inflated.
    MintAuthority(Pubkey),
    /// Accounts can be frozen.
    FreezeAuthority(Pubkey),
    /// A delegate can move any holder's tokens.
    PermanentDelegate(Pubkey),
    /// Transfers are charged a fee (applied to quotes, not ignored).
    TransferFee,
    /// Displayed amounts are scaled; raw amounts are unaffected.
    ScaledUiAmount,
    /// Burning requires permission.
    PermissionedBurn,
}

/// The verdict for one mint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafetyVerdict {
    /// Whether it can be sold.
    pub sellable: Tristate,
    /// Why not, when it cannot.
    pub blocks: Vec<Block>,
    /// Extensions whose effect is not understood here.
    pub unknown: Vec<Extension>,
    /// Informational risks.
    pub risks: Vec<Risk>,
}

/// Assess a decoded mint.
#[must_use]
pub fn assess(mint: &MintInfo) -> SafetyVerdict {
    let mut blocks = Vec::new();
    let mut unknown = Vec::new();
    let mut risks = Vec::new();
    if let Some(authority) = mint.mint_authority {
        risks.push(Risk::MintAuthority(authority));
    }
    if let Some(authority) = mint.freeze_authority {
        risks.push(Risk::FreezeAuthority(authority));
    }
    for extension in &mint.extensions {
        match extension {
            Extension::NonTransferable => blocks.push(Block::NonTransferable),
            Extension::Pausable => blocks.push(Block::Pausable {
                paused: mint.paused.unwrap_or(true),
            }),
            Extension::TransferHook => {
                if let Some(program) = mint.transfer_hook_program {
                    blocks.push(Block::TransferHook(program));
                }
            }
            Extension::DefaultAccountState => {
                if mint.default_frozen {
                    blocks.push(Block::DefaultFrozen);
                }
            }
            Extension::PermanentDelegate => {
                if let Some(delegate) = mint.permanent_delegate {
                    risks.push(Risk::PermanentDelegate(delegate));
                }
            }
            Extension::TransferFeeConfig => risks.push(Risk::TransferFee),
            Extension::ScaledUiAmount => risks.push(Risk::ScaledUiAmount),
            Extension::PermissionedBurn => risks.push(Risk::PermissionedBurn),
            Extension::MintCloseAuthority
            | Extension::MetadataPointer
            | Extension::TokenMetadata
            | Extension::GroupPointer
            | Extension::TokenGroup
            | Extension::GroupMemberPointer
            | Extension::TokenGroupMember
            | Extension::InterestBearingConfig => {}
            Extension::ConfidentialTransferMint
            | Extension::ConfidentialTransferFeeConfig
            | Extension::ConfidentialMintBurn
            | Extension::Other(_) => unknown.push(*extension),
        }
    }
    let sellable = if !blocks.is_empty() {
        Tristate::No
    } else if !unknown.is_empty() {
        Tristate::Unknown
    } else {
        Tristate::Yes
    };
    SafetyVerdict {
        sellable,
        blocks,
        unknown,
        risks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn base_mint(supply: u64, decimals: u8, mint_auth: bool, freeze: bool) -> Vec<u8> {
        let mut d = vec![0u8; MINT_LEN];
        if mint_auth {
            d[0] = 1;
            d[4..36].fill(7);
        }
        d[36..44].copy_from_slice(&supply.to_le_bytes());
        d[44] = decimals;
        d[45] = 1;
        if freeze {
            d[46] = 1;
            d[50..82].fill(8);
        }
        d
    }

    fn with_extensions(exts: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut d = base_mint(1_000, 6, false, false);
        d.resize(ACCOUNT_TYPE_OFFSET, 0);
        d.push(ACCOUNT_TYPE_MINT);
        for (ty, value) in exts {
            d.extend_from_slice(&ty.to_le_bytes());
            d.extend_from_slice(&u16::try_from(value.len()).unwrap().to_le_bytes());
            d.extend_from_slice(value);
        }
        d
    }

    fn fee_config(bps: u16, max: u64, newer_epoch: u64) -> Vec<u8> {
        let mut v = vec![0u8; 108];
        // older: epoch 0, max, bps 0
        v[72..80].copy_from_slice(&0u64.to_le_bytes());
        v[80..88].copy_from_slice(&max.to_le_bytes());
        v[88..90].copy_from_slice(&0u16.to_le_bytes());
        v[90..98].copy_from_slice(&newer_epoch.to_le_bytes());
        v[98..106].copy_from_slice(&max.to_le_bytes());
        v[106..108].copy_from_slice(&bps.to_le_bytes());
        v
    }

    #[test]
    fn a_plain_spl_mint_is_sellable_with_its_authorities_reported() {
        let info = decode_mint(&TOKEN_PROGRAM, &base_mint(5, 9, true, true)).unwrap();
        assert_eq!(info.decimals, 9);
        assert_eq!(info.supply, 5);
        let verdict = assess(&info);
        assert_eq!(verdict.sellable, Tristate::Yes);
        assert_eq!(verdict.risks.len(), 2);
    }

    #[test]
    fn wrong_owner_short_and_uninitialized_mints_are_errors() {
        assert_eq!(
            decode_mint(&Pubkey::default(), &base_mint(0, 0, false, false)),
            Err(MintError::NotATokenProgram)
        );
        assert_eq!(
            decode_mint(&TOKEN_PROGRAM, &[0; 10]),
            Err(MintError::TooShort(10))
        );
        let mut d = base_mint(0, 0, false, false);
        d[45] = 0;
        assert_eq!(
            decode_mint(&TOKEN_PROGRAM, &d),
            Err(MintError::Uninitialized)
        );
    }

    #[test]
    fn blocking_extensions_block() {
        let cases: Vec<(u16, Vec<u8>, Block)> = vec![
            (9, vec![], Block::NonTransferable),
            (
                26,
                [vec![0u8; 32], vec![0]].concat(),
                Block::Pausable { paused: false },
            ),
            (
                14,
                [vec![0u8; 32], vec![3u8; 32]].concat(),
                Block::TransferHook(Pubkey::new([3; 32])),
            ),
            (6, vec![2], Block::DefaultFrozen),
        ];
        for (ty, value, expected) in cases {
            let info = decode_mint(&TOKEN_2022_PROGRAM, &with_extensions(&[(ty, value)])).unwrap();
            let verdict = assess(&info);
            assert_eq!(verdict.sellable, Tristate::No, "{expected:?}");
            assert_eq!(verdict.blocks, vec![expected]);
        }
    }

    #[test]
    fn a_hook_extension_with_no_program_does_not_block() {
        let info = decode_mint(
            &TOKEN_2022_PROGRAM,
            &with_extensions(&[(14, vec![0u8; 64])]),
        )
        .unwrap();
        assert_eq!(assess(&info).sellable, Tristate::Yes);
    }

    #[test]
    fn unknown_and_confidential_extensions_are_unknown_not_yes() {
        for ty in [4u16, 16, 24, 999] {
            let info = decode_mint(
                &TOKEN_2022_PROGRAM,
                &with_extensions(&[(ty, vec![0u8; 10])]),
            )
            .unwrap();
            assert_eq!(assess(&info).sellable, Tristate::Unknown, "type {ty}");
        }
    }

    #[test]
    fn metadata_extensions_are_benign() {
        let info = decode_mint(
            &TOKEN_2022_PROGRAM,
            &with_extensions(&[(18, vec![0u8; 64]), (19, vec![1u8; 120])]),
        )
        .unwrap();
        assert_eq!(assess(&info).sellable, Tristate::Yes);
        assert_eq!(
            info.extensions,
            vec![Extension::MetadataPointer, Extension::TokenMetadata]
        );
    }

    #[test]
    fn transfer_fee_schedules_select_by_epoch() {
        let info = decode_mint(
            &TOKEN_2022_PROGRAM,
            &with_extensions(&[(1, fee_config(250, 1_000_000, 100))]),
        )
        .unwrap();
        let config = info.transfer_fee.unwrap();
        assert_eq!(config.at_epoch(99).basis_points, 0);
        assert_eq!(config.at_epoch(100).basis_points, 250);
        assert_eq!(assess(&info).risks, vec![Risk::TransferFee]);
    }

    #[test]
    fn transfer_fee_arithmetic_matches_the_program_examples() {
        // From spl-token-2022-interface transfer_fee tests.
        let fee = TransferFee {
            epoch: 0,
            maximum_fee: 5_000,
            basis_points: 1,
        };
        assert_eq!(fee.fee(1), 1, "minimum fee rounds up");
        assert_eq!(fee.fee(10_000), 1);
        assert_eq!(fee.fee(10_001), 2);
        assert_eq!(fee.fee(0), 0);
        assert_eq!(fee.fee(u64::MAX), 5_000, "capped");
        let free = TransferFee {
            epoch: 0,
            maximum_fee: 0,
            basis_points: 10_000,
        };
        assert_eq!(free.fee(u64::MAX), 0, "zero cap means zero fee");
        // pre-fee amount examples from the interface docs: 10% fee, net 9 -> 10.
        let ten_percent = TransferFee {
            epoch: 0,
            maximum_fee: u64::MAX,
            basis_points: 1_000,
        };
        assert_eq!(ten_percent.pre_fee_amount(9), Some(10));
        assert_eq!(ten_percent.pre_fee_amount(0), Some(0));
    }

    #[test]
    fn malformed_extension_data_is_an_error() {
        // Declared length runs past the account.
        let mut d = with_extensions(&[]);
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&200u16.to_le_bytes());
        d.extend_from_slice(&[0; 10]);
        assert!(decode_mint(&TOKEN_2022_PROGRAM, &d).is_err());
        // Wrong fixed size.
        assert!(decode_mint(&TOKEN_2022_PROGRAM, &with_extensions(&[(1, vec![0; 107])])).is_err());
        // Non-zero padding.
        let mut d = with_extensions(&[]);
        d[100] = 1;
        assert!(decode_mint(&TOKEN_2022_PROGRAM, &d).is_err());
        // SPL Token cannot carry extensions.
        assert!(decode_mint(&TOKEN_PROGRAM, &with_extensions(&[])).is_err());
    }

    proptest! {
        #[test]
        fn arbitrary_mint_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..400), t22 in any::<bool>()) {
            let owner = if t22 { TOKEN_2022_PROGRAM } else { TOKEN_PROGRAM };
            if let Ok(info) = decode_mint(&owner, &data) {
                let _ = assess(&info);
            }
        }

        #[test]
        fn fee_never_exceeds_amount_or_cap(amount in any::<u64>(), bps in 0u16..=10_000, cap in any::<u64>()) {
            let fee = TransferFee { epoch: 0, maximum_fee: cap, basis_points: bps };
            let charged = fee.fee(amount);
            prop_assert!(charged <= amount);
            prop_assert!(charged <= cap);
        }

        #[test]
        fn pre_fee_amount_nets_at_least_the_target(net in 0u64..u64::MAX / 4, bps in 0u16..10_000, cap in 0u64..1_000_000_000) {
            let fee = TransferFee { epoch: 0, maximum_fee: cap, basis_points: bps };
            if let Some(gross) = fee.pre_fee_amount(net) {
                prop_assert!(gross - fee.fee(gross) >= net);
            }
        }
    }
}
