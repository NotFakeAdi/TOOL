//! The current (v0) message format: fees expressed as compute-budget
//! instructions.
//!
//! Constants and arithmetic here follow Solana's documented fee model:
//! a base fee of 5,000 lamports per signature, and a prioritization fee of
//! `ceil(compute_unit_price * compute_unit_limit / 1_000_000)` lamports
//! charged on the **requested** compute-unit limit.

use tool_errors::NotSupported;
use tool_types::{Lamports, Pubkey};

use crate::{
    FeeEncoding, FeeError, FormatId, InstructionDraft, InstructionTag, MessageDraft,
    TransactionFormat,
};

/// Base fee per signature, in lamports.
pub const BASE_FEE_PER_SIGNATURE: u64 = 5_000;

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
pub const CU_MARGIN_BPS: u32 = 11_000; // 110%

/// The v0 format.
#[derive(Clone, Copy, Debug, Default)]
pub struct V0Format;

impl V0Format {
    /// Priority fee for a limit/price pair, rounding up as the runtime does.
    fn priority_fee(cu_limit: u32, cu_price_micro_lamports: u64) -> Result<u64, FeeError> {
        let product = u128::from(cu_price_micro_lamports) * u128::from(cu_limit);
        let ceil = product.div_ceil(u128::from(MICRO_PER_LAMPORT));
        u64::try_from(ceil).map_err(|_| FeeError::Overflow)
    }

    /// Apply the compute-unit margin to a measured figure.
    fn with_margin(measured_cu: u32) -> u32 {
        let scaled = u64::from(measured_cu) * u64::from(CU_MARGIN_BPS) / 10_000;
        u32::try_from(scaled)
            .unwrap_or(MAX_CU_PER_TX)
            .clamp(1, MAX_CU_PER_TX)
    }
}

impl TransactionFormat for V0Format {
    fn id(&self) -> FormatId {
        FormatId::V0
    }

    fn supports(&self, encoding: &FeeEncoding) -> bool {
        matches!(encoding, FeeEncoding::ComputeBudget { .. })
    }

    fn base_fee(&self, signatures: u32) -> Lamports {
        Lamports::new(u64::from(signatures).saturating_mul(BASE_FEE_PER_SIGNATURE))
    }

    fn encode_fee(
        &self,
        priority_budget: Lamports,
        measured_cu: Option<u32>,
    ) -> Result<FeeEncoding, FeeError> {
        let cu_limit = measured_cu.map_or(DEFAULT_CU_LIMIT, Self::with_margin);
        // Largest price whose ceil()ed fee still fits the budget.
        let price = u128::from(priority_budget.get()) * u128::from(MICRO_PER_LAMPORT)
            / u128::from(cu_limit);
        let cu_price_micro_lamports = u64::try_from(price).map_err(|_| FeeError::Overflow)?;
        Ok(FeeEncoding::ComputeBudget {
            cu_limit,
            cu_price_micro_lamports,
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
            } => {
                let base = self.base_fee(signatures).get();
                let priority = Self::priority_fee(*cu_limit, *cu_price_micro_lamports)?;
                base.checked_add(priority)
                    .map(Lamports::new)
                    .ok_or(FeeError::Overflow)
            }
            FeeEncoding::MessageLevelFee { .. } => Err(FeeError::NotSupported(NotSupported::new(
                "FeeEncoding::MessageLevelFee in the v0 format",
                "reserved until the message-level fee format ships and is verified against its documentation",
            ))),
        }
    }

    fn apply_fee(&self, message: &mut MessageDraft, encoding: FeeEncoding) -> Result<(), FeeError> {
        if !self.supports(&encoding) {
            return Err(FeeError::UnsupportedEncoding { format: self.id() });
        }
        message
            .instructions
            .retain(|i| i.tag != InstructionTag::ComputeBudget);
        message.instructions.insert(
            0,
            InstructionDraft {
                program: Pubkey::default(),
                writable: Vec::new(),
                readonly: Vec::new(),
                data: Vec::new(),
                lamports: None,
                tag: InstructionTag::ComputeBudget,
            },
        );
        message.fee = Some(encoding);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn base_fee_follows_the_documented_five_thousand_per_signature() {
        assert_eq!(V0Format.base_fee(1).get(), 5_000);
        assert_eq!(V0Format.base_fee(2).get(), 10_000);
        assert_eq!(V0Format.base_fee(0).get(), 0);
    }

    #[test]
    fn priority_fee_matches_the_documented_formula() {
        // ceil(1_000 micro-lamports * 200_000 CU / 1_000_000) = 200 lamports
        let encoding = FeeEncoding::ComputeBudget {
            cu_limit: 200_000,
            cu_price_micro_lamports: 1_000,
        };
        assert_eq!(
            V0Format.fee_of_encoding(&encoding, 1).unwrap().get(),
            5_000 + 200
        );
    }

    #[test]
    fn priority_fee_rounds_up_not_down() {
        // 1 * 1 / 1_000_000 is a fraction of a lamport and must cost 1, not 0.
        let encoding = FeeEncoding::ComputeBudget {
            cu_limit: 1,
            cu_price_micro_lamports: 1,
        };
        assert_eq!(V0Format.fee_of_encoding(&encoding, 0).unwrap().get(), 1);
    }

    #[test]
    fn the_charge_is_on_the_requested_limit_not_on_usage() {
        // Two encodings with the same price but different requested limits must
        // cost different amounts, which is exactly why an inflated limit is a
        // real cost rather than free insurance.
        let small = FeeEncoding::ComputeBudget {
            cu_limit: 100_000,
            cu_price_micro_lamports: 1_000,
        };
        let large = FeeEncoding::ComputeBudget {
            cu_limit: 1_000_000,
            cu_price_micro_lamports: 1_000,
        };
        let small_fee = V0Format.fee_of_encoding(&small, 1).unwrap().get();
        let large_fee = V0Format.fee_of_encoding(&large, 1).unwrap().get();
        assert!(
            large_fee > small_fee,
            "{large_fee} should exceed {small_fee}"
        );
    }

    #[test]
    fn measured_compute_units_get_the_documented_margin() {
        let encoding = V0Format
            .encode_fee(Lamports::new(1_000), Some(100_000))
            .unwrap();
        match encoding {
            FeeEncoding::ComputeBudget { cu_limit, .. } => assert_eq!(cu_limit, 110_000),
            other => panic!("expected a compute budget encoding, got {other:?}"),
        }
    }

    #[test]
    fn without_a_measurement_the_default_limit_is_used() {
        let encoding = V0Format.encode_fee(Lamports::new(1_000), None).unwrap();
        match encoding {
            FeeEncoding::ComputeBudget { cu_limit, .. } => assert_eq!(cu_limit, DEFAULT_CU_LIMIT),
            other => panic!("expected a compute budget encoding, got {other:?}"),
        }
    }

    #[test]
    fn the_v0_format_refuses_the_reserved_message_level_fee() {
        let encoding = FeeEncoding::MessageLevelFee {
            max_fee_lamports: 10_000,
        };
        assert!(!V0Format.supports(&encoding));
        let err = V0Format
            .fee_of_encoding(&encoding, 1)
            .expect_err("must refuse");
        assert!(matches!(err, FeeError::NotSupported(_)), "got {err:?}");
        let mut message = MessageDraft::default();
        assert!(
            V0Format.apply_fee(&mut message, encoding).is_err(),
            "a reserved encoding must fail loudly, not be silently ignored"
        );
    }

    #[test]
    fn fee_of_requires_a_fee_directive() {
        let message = MessageDraft::default();
        assert_eq!(
            V0Format.fee_of(&message),
            Err(FeeError::MissingFeeDirective)
        );
    }

    #[test]
    fn apply_fee_is_idempotent_and_does_not_stack_compute_budget_instructions() {
        let mut message = MessageDraft::default();
        let encoding = V0Format
            .encode_fee(Lamports::new(500), Some(50_000))
            .unwrap();
        V0Format.apply_fee(&mut message, encoding).unwrap();
        V0Format.apply_fee(&mut message, encoding).unwrap();
        assert_eq!(message.tagged(InstructionTag::ComputeBudget).count(), 1);
        assert_eq!(
            V0Format.fee_of(&message).unwrap().get(),
            5_000_u64.saturating_mul(0) + V0Format.fee_of_encoding(&encoding, 0).unwrap().get()
        );
    }

    proptest! {
        #[test]
        fn encoded_priority_never_exceeds_the_budget(budget in 0u64..10_000_000, cu in 1u32..1_400_000) {
            let encoding = V0Format.encode_fee(Lamports::new(budget), Some(cu)).unwrap();
            let total = V0Format.fee_of_encoding(&encoding, 0).unwrap().get();
            prop_assert!(
                total <= budget,
                "priority fee {total} exceeded budget {budget} for {cu} CU"
            );
        }

        #[test]
        fn fee_arithmetic_never_panics(limit in any::<u32>(), price in any::<u64>(), sigs in any::<u32>()) {
            let encoding = FeeEncoding::ComputeBudget { cu_limit: limit, cu_price_micro_lamports: price };
            let _ = V0Format.fee_of_encoding(&encoding, sigs);
        }
    }
}
