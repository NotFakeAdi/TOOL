//! Anchor framework event carriers — mechanics only, no program layouts.
//!
//! Anchor programs publish events in one of two ways:
//!
//! 1. **`emit_cpi!`**: the program invokes *itself* through its event
//!    authority with data `EVENT_IX_TAG ‖ event discriminator ‖ borsh body`.
//!    The event appears as an inner instruction one level below the
//!    instruction that emitted it. This survives log truncation.
//! 2. **`emit!`**: the program writes `Program data: base64(discriminator ‖
//!    body)` to its logs. This is lost if logs are truncated.
//!
//! Which programs use which, and what the bodies mean, is adapter knowledge.

use crate::{ChainTransaction, ChainTxError, Invocation, InvocationPosition};
use tool_types::Pubkey;

/// The instruction tag Anchor prefixes to self-CPI events.
pub const EVENT_IX_TAG: [u8; 8] = [0xe4, 0x45, 0xa5, 0x2e, 0x51, 0xcb, 0x9a, 0x1d];

/// An event with the invocation that emitted it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmittedEvent {
    /// The instruction that emitted the event.
    pub emitter: InvocationPosition,
    /// Index of the emitter in [`ChainTransaction::invocations`].
    pub emitter_index: usize,
    /// The 8-byte event discriminator.
    pub discriminator: [u8; 8],
    /// The borsh-encoded body.
    pub body: Vec<u8>,
}

fn split_event(bytes: &[u8]) -> Option<([u8; 8], &[u8])> {
    let disc: [u8; 8] = bytes.get(..8)?.try_into().ok()?;
    Some((disc, &bytes[8..]))
}

/// Events `program` emitted through self-CPI, each attributed to its
/// emitting invocation.
///
/// The emitter is the nearest preceding invocation of the same program one
/// stack level up. An event CPI without such a parent is a malformed
/// transaction and an error, not a guess.
///
/// # Errors
/// [`ChainTxError`] if invocations cannot be resolved or an event has no
/// emitter.
pub fn cpi_events(
    tx: &ChainTransaction,
    program: &Pubkey,
) -> Result<Vec<EmittedEvent>, ChainTxError> {
    let invocations = tx.invocations()?;
    let mut out = Vec::new();
    for (i, inv) in invocations.iter().enumerate() {
        if inv.program_id != *program || inv.stack_height < 2 {
            continue;
        }
        let Some(rest) = inv.data.strip_prefix(&EVENT_IX_TAG) else {
            continue;
        };
        let Some((discriminator, body)) = split_event(rest) else {
            return Err(ChainTxError::Malformed(
                "event CPI shorter than a discriminator".to_owned(),
            ));
        };
        let emitter_index = find_emitter(&invocations, i, program).ok_or_else(|| {
            ChainTxError::Malformed(format!(
                "event CPI at invocation {i} has no emitting parent"
            ))
        })?;
        out.push(EmittedEvent {
            emitter: invocations[emitter_index].position,
            emitter_index,
            discriminator,
            body: body.to_vec(),
        });
    }
    Ok(out)
}

fn find_emitter(
    invocations: &[Invocation<'_>],
    event_index: usize,
    program: &Pubkey,
) -> Option<usize> {
    let event = &invocations[event_index];
    invocations[..event_index]
        .iter()
        .enumerate()
        .rev()
        .take_while(|(_, inv)| inv.position.outer == event.position.outer)
        .find(|(_, inv)| inv.stack_height + 1 == event.stack_height)
        .filter(|(_, inv)| inv.program_id == *program)
        .map(|(i, _)| i)
}

/// Events `program` wrote to its logs with `emit!`, attributed to the frame
/// that wrote them.
///
/// Returns the events and whether logs were truncated; a truncated result is
/// incomplete and callers must not treat absence as proof of no event.
///
/// # Errors
/// [`ChainTxError::LogAlignment`] if logs are missing or misaligned.
pub fn log_events(
    tx: &ChainTransaction,
    program: &Pubkey,
) -> Result<(Vec<EmittedEvent>, bool), ChainTxError> {
    let (frames, parsed) = tx.frames_by_invocation()?;
    let invocations = tx.invocations()?;
    let mut out = Vec::new();
    for (i, frame) in frames.iter().enumerate() {
        let Some(frame) = frame else { continue };
        if frame.program != *program {
            continue;
        }
        for line in &frame.data {
            // Anchor's `emit!` writes one field per line.
            let [bytes] = line.as_slice() else { continue };
            if let Some((discriminator, body)) = split_event(bytes) {
                out.push(EmittedEvent {
                    emitter: invocations[i].position,
                    emitter_index: i,
                    discriminator,
                    body: body.to_vec(),
                });
            }
        }
    }
    Ok((out, parsed.truncated))
}
