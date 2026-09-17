//! Legacy and v0 messages: fees expressed as compute-budget instructions.
//!
//! A base fee of 5,000 lamports per signature, and a prioritization fee of
//! `ceil(compute_unit_price × compute_unit_limit / 1_000_000)` lamports
//! charged on the **requested** compute-unit limit.

use tool_chain_tx::wire::MessageVersion;
use tool_types::tx::Instruction;
use tool_types::{Lamports, Pubkey};

use crate::compile::{self, CompileError, Compiled};
use crate::{
    FeeEncoding, FeeError, FormatId, InstructionDraft, InstructionTag, MessageDraft,
    TransactionFormat,
};

/// Micro-lamports per lamport.
pub const MICRO_PER_LAMPORT: u64 = 1_000_000;

/// Maximum compute units a single transaction may request.
pub const MAX_CU_PER_TX: u32 = 1_400_000;

/// Compute-unit limit used when simulation has not measured one.
pub const DEFAULT_CU_LIMIT: u32 = 200_000;

/// Safety margin applied to a measured compute-unit figure, in basis points.
///
/// The margin is a real cost: the priority fee is charged on the requested
/// limit, so an inflated limit is money spent, not free insurance.
pub const CU_MARGIN_BPS: u32 = 11_000;

/// `ComputeBudget111111111111111111111111111111`.
pub const COMPUTE_BUDGET_PROGRAM: Pubkey = Pubkey::new([
    3, 6, 70, 111, 229, 33, 23, 50, 255, 236, 173, 186, 114, 195, 155, 231, 188, 140, 229, 187,
    197, 247, 18, 107, 44, 67, 155, 58, 64, 0, 0, 0,
]);

/// `SetComputeUnitLimit` discriminant.
const SET_COMPUTE_UNIT_LIMIT: u8 = 2;
/// `SetComputeUnitPrice` discriminant.
const SET_COMPUTE_UNIT_PRICE: u8 = 3;

/// Priority fee for a limit/price pair, rounding up as the runtime does.
///
/// # Errors
/// [`FeeError::Overflow`] if the fee does not fit a u64.
pub fn priority_fee(cu_limit: u32, cu_price_micro_lamports: u64) -> Result<u64, FeeError> {
    let product = u128::from(cu_price_micro_lamports) * u128::from(cu_limit);
    u64::try_from(product.div_ceil(u128::from(MICRO_PER_LAMPORT))).map_err(|_| FeeError::Overflow)
}

/// Apply the compute-unit margin to a measured figure.
#[must_use]
pub fn with_margin(measured_cu: u32) -> u32 {
    let scaled = u64::from(measured_cu) * u64::from(CU_MARGIN_BPS) / 10_000;
    u32::try_from(scaled)
        .unwrap_or(MAX_CU_PER_TX)
        .clamp(1, MAX_CU_PER_TX)
}

/// The compute-budget instructions for an encoding.
#[must_use]
pub fn compute_budget_instructions(
    cu_limit: u32,
    cu_price_micro_lamports: u64,
) -> [InstructionDraft; 2] {
    let draft = |data: Vec<u8>| InstructionDraft {
        instruction: Instruction {
            program_id: COMPUTE_BUDGET_PROGRAM,
            accounts: Vec::new(),
            data,
        },
        lamports: None,
        tag: InstructionTag::ComputeBudget,
    };
    let mut limit = vec![SET_COMPUTE_UNIT_LIMIT];
    limit.extend_from_slice(&cu_limit.to_le_bytes());
    let mut price = vec![SET_COMPUTE_UNIT_PRICE];
    price.extend_from_slice(&cu_price_micro_lamports.to_le_bytes());
    [draft(limit), draft(price)]
}

/// Shared implementation of legacy and v0 formats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeBudgetFormat {
    version: MessageVersion,
}

/// The v0 format: lookup tables allowed.
#[allow(
    non_upper_case_globals,
    reason = "reads as the format's name at call sites"
)]
pub const V0Format: ComputeBudgetFormat = ComputeBudgetFormat {
    version: MessageVersion::V0,
};

/// The legacy format: no lookup tables.
#[allow(
    non_upper_case_globals,
    reason = "reads as the format's name at call sites"
)]
pub const LegacyFormat: ComputeBudgetFormat = ComputeBudgetFormat {
    version: MessageVersion::Legacy,
};

impl TransactionFormat for ComputeBudgetFormat {
    fn id(&self) -> FormatId {
        if self.version == MessageVersion::V0 {
            FormatId::V0
        } else {
            FormatId::Legacy
        }
    }

    fn supports(&self, encoding: &FeeEncoding) -> bool {
        matches!(encoding, FeeEncoding::ComputeBudget { .. })
    }

    fn encode_fee(
        &self,
        priority_budget: Lamports,
        measured_cu: Option<u32>,
    ) -> Result<FeeEncoding, FeeError> {
        let cu_limit = measured_cu.map_or(DEFAULT_CU_LIMIT, with_margin);
        // Largest price whose ceiled fee still fits the budget.
        let price = u128::from(priority_budget.get()) * u128::from(MICRO_PER_LAMPORT)
            / u128::from(cu_limit);
        Ok(FeeEncoding::ComputeBudget {
            cu_limit,
            cu_price_micro_lamports: u64::try_from(price).map_err(|_| FeeError::Overflow)?,
        })
    }

    fn fee_of_encoding(
        &self,
        encoding: &FeeEncoding,
        signatures: u32,
    ) -> Result<Lamports, FeeError> {
        match encoding {
            FeeEncoding::ComputeBudget {
                cu_limit,
                cu_price_micro_lamports,
            } => self
                .base_fee(signatures)
                .get()
                .checked_add(priority_fee(*cu_limit, *cu_price_micro_lamports)?)
                .map(Lamports::new)
                .ok_or(FeeError::Overflow),
            FeeEncoding::MessageLevelFee { .. } => {
                Err(FeeError::UnsupportedEncoding { format: self.id() })
            }
        }
    }

    fn apply_fee(&self, message: &mut MessageDraft, encoding: FeeEncoding) -> Result<(), FeeError> {
        let FeeEncoding::ComputeBudget {
            cu_limit,
            cu_price_micro_lamports,
        } = encoding
        else {
            return Err(FeeError::UnsupportedEncoding { format: self.id() });
        };
        message
            .instructions
            .retain(|i| i.tag != InstructionTag::ComputeBudget);
        let [limit, price] = compute_budget_instructions(cu_limit, cu_price_micro_lamports);
        message.instructions.insert(0, price);
        message.instructions.insert(0, limit);
        message.fee = Some(encoding);
        Ok(())
    }

    fn compile(&self, message: &MessageDraft) -> Result<Compiled, CompileError> {
        match message.fee {
            None => return Err(CompileError::MissingFee),
            Some(FeeEncoding::ComputeBudget { .. }) => {}
            Some(_) => return Err(CompileError::UnsupportedFee),
        }
        compile::compile(message, self.version, None)
    }
}
