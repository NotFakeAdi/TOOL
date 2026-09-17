//! Version 1 messages (SIMD-0385): the fee lives in message configuration.
//!
//! The configuration mask's bits 0–1 carry an 8-byte priority fee in
//! lamports and bit 2 a 4-byte compute-unit limit (layout from
//! `solana-message` 5.0, decoded by `tool-chain-tx`). The fee rule
//! `fee = 5 000 × signatures + priority_fee` holds on every one of the 190
//! recorded mainnet v1 transactions (`tests/formats.rs`).

use tool_chain_tx::wire::{MessageVersion, V1Config};
use tool_types::Lamports;

use crate::compile::{self, CompileError, Compiled};
use crate::v0::{DEFAULT_CU_LIMIT, with_margin};
use crate::{FeeEncoding, FeeError, FormatId, InstructionTag, MessageDraft, TransactionFormat};

/// The v1 format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct V1Format;

impl TransactionFormat for V1Format {
    fn id(&self) -> FormatId {
        FormatId::V1
    }

    fn supports(&self, encoding: &FeeEncoding) -> bool {
        matches!(encoding, FeeEncoding::MessageLevelFee { .. })
    }

    fn encode_fee(
        &self,
        priority_budget: Lamports,
        measured_cu: Option<u32>,
    ) -> Result<FeeEncoding, FeeError> {
        Ok(FeeEncoding::MessageLevelFee {
            priority_fee_lamports: priority_budget.get(),
            compute_unit_limit: measured_cu.map_or(DEFAULT_CU_LIMIT, with_margin),
        })
    }

    fn fee_of_encoding(
        &self,
        encoding: &FeeEncoding,
        signatures: u32,
    ) -> Result<Lamports, FeeError> {
        match encoding {
            FeeEncoding::MessageLevelFee {
                priority_fee_lamports,
                ..
            } => self
                .base_fee(signatures)
                .get()
                .checked_add(*priority_fee_lamports)
                .map(Lamports::new)
                .ok_or(FeeError::Overflow),
            FeeEncoding::ComputeBudget { .. } => {
                Err(FeeError::UnsupportedEncoding { format: self.id() })
            }
        }
    }

    fn apply_fee(&self, message: &mut MessageDraft, encoding: FeeEncoding) -> Result<(), FeeError> {
        if !self.supports(&encoding) {
            return Err(FeeError::UnsupportedEncoding { format: self.id() });
        }
        // Budget instructions would be a second, conflicting fee statement.
        message
            .instructions
            .retain(|i| i.tag != InstructionTag::ComputeBudget);
        message.fee = Some(encoding);
        Ok(())
    }

    fn compile(&self, message: &MessageDraft) -> Result<Compiled, CompileError> {
        let Some(FeeEncoding::MessageLevelFee {
            priority_fee_lamports,
            compute_unit_limit,
        }) = message.fee
        else {
            return Err(if message.fee.is_none() {
                CompileError::MissingFee
            } else {
                CompileError::UnsupportedFee
            });
        };
        let mut values = priority_fee_lamports.to_le_bytes().to_vec();
        values.extend_from_slice(&compute_unit_limit.to_le_bytes());
        compile::compile(
            message,
            MessageVersion::V1,
            Some(V1Config {
                mask: 0b111,
                values,
            }),
        )
    }
}
