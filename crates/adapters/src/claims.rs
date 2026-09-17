//! Fail closed on trades the adapter cannot see.
//!
//! Adapters recognise swaps by their instruction and then read the event the
//! instruction emitted. If a program upgrade adds a new trade instruction
//! that emits the same event, the instruction is unknown and would be skipped
//! — a real trade silently missing from the output. These checks turn that
//! into an error: every trade event must have been claimed by a recognised
//! instruction.

use tool_chain_tx::anchor::EmittedEvent;

use crate::DecodeError;

/// Error unless every event with one of `discriminators` was emitted by an
/// invocation in `claimed` (indices into the transaction's invocations).
///
/// # Errors
/// [`DecodeError::UnsupportedLayout`] naming `what`.
pub(crate) fn every_trade_event_claimed(
    events: &[EmittedEvent],
    discriminators: &[[u8; 8]],
    claimed: &[usize],
    what: &'static str,
) -> Result<(), DecodeError> {
    let orphaned = events
        .iter()
        .any(|e| discriminators.contains(&e.discriminator) && !claimed.contains(&e.emitter_index));
    if orphaned {
        return Err(DecodeError::UnsupportedLayout {
            what,
            detail: "a trade event was emitted by an instruction this adapter does not recognise",
        });
    }
    Ok(())
}
