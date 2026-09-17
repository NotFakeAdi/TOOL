//! Errors raised by programs every adapter calls into, and by the Anchor
//! framework itself. Protocol-specific codes live in each protocol module.

use tool_chain_tx::InstructionFailure;
use tool_types::Pubkey;

use crate::{FailureClass, keys};

/// Classify an error raised by the token programs, the system program, or
/// Anchor's framework range, with the program's name for it.
#[must_use]
pub fn classify_common(
    program: &Pubkey,
    error: &InstructionFailure,
) -> Option<(FailureClass, &'static str)> {
    match error {
        InstructionFailure::Custom(code) => {
            let code = *code;
            if *program == keys::TOKEN_PROGRAM || *program == keys::TOKEN_2022_PROGRAM {
                // spl-token TokenError, shared numbering with Token-2022.
                return Some(match code {
                    1 => (
                        FailureClass::InsufficientFunds,
                        "TokenError::InsufficientFunds",
                    ),
                    3 => (FailureClass::AccountMissing, "TokenError::MintMismatch"),
                    4 => (FailureClass::AccountMissing, "TokenError::OwnerMismatch"),
                    17 => (FailureClass::TokenRestriction, "TokenError::AccountFrozen"),
                    _ => (FailureClass::Unknown, "TokenError (other)"),
                });
            }
            if *program == keys::SYSTEM_PROGRAM {
                return Some(match code {
                    1 => (
                        FailureClass::InsufficientFunds,
                        "SystemError::ResultWithNegativeLamports",
                    ),
                    0 => (
                        FailureClass::AccountMissing,
                        "SystemError::AccountAlreadyInUse",
                    ),
                    _ => (FailureClass::Unknown, "SystemError (other)"),
                });
            }
            // Anchor framework ranges (anchor-lang ErrorCode).
            match code {
                100..=103 => Some((FailureClass::AccountMissing, "Anchor instruction error")),
                2000..=2999 => Some((FailureClass::AccountMissing, "Anchor constraint violation")),
                3000..=3999 => Some((FailureClass::AccountMissing, "Anchor account error")),
                _ => None,
            }
        }
        InstructionFailure::Runtime(name) => Some(match name.as_str() {
            "InsufficientFunds" => (FailureClass::InsufficientFunds, "InsufficientFunds"),
            "ComputationalBudgetExceeded" | "ProgramFailedToComplete" => (
                FailureClass::ComputeBudgetExceeded,
                "ComputationalBudgetExceeded",
            ),
            "NotEnoughAccountKeys"
            | "MissingAccount"
            | "InvalidAccountData"
            | "AccountNotExecutable" => (FailureClass::AccountMissing, "account error"),
            "InvalidAccountOwner" | "IncorrectProgramId" => {
                (FailureClass::AccountMissing, "account owner error")
            }
            _ => (FailureClass::Unknown, "runtime error"),
        }),
    }
}
