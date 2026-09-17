//! Program log parsing: the runtime's log lines, grouped per invocation.
//!
//! The runtime writes, for every program invocation, an `invoke [depth]`
//! line, the program's own `Program log:` / `Program data:` / `Program
//! return:` lines, a `consumed` line and a `success` or `failed:` line.
//! Invocations appear in execution order, which is the same pre-order as a
//! transaction's top-level instructions interleaved with their inner
//! instructions — that correspondence is checked, not assumed, in
//! [`crate::ChainTransaction::frames_by_invocation`].
//!
//! Logs are bounded by the runtime; past the limit it writes `Log truncated`
//! and nothing more. Frames after truncation simply do not exist, and callers
//! that need them must treat that as missing data, never as an empty result.

use base64::Engine as _;
use tool_types::Pubkey;

use crate::pubkey_from_base58;

/// How an invocation ended, as far as the logs say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameOutcome {
    /// `Program <id> success`.
    Success,
    /// `Program <id> failed: <reason>`.
    Failed(String),
    /// No closing line: the transaction failed deeper, or logs were truncated.
    Incomplete,
}

/// One invocation's log lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogFrame {
    /// The invoked program.
    pub program: Pubkey,
    /// Invocation depth as logged (1 = top level).
    pub depth: u32,
    /// `Program log:` messages, without the prefix.
    pub messages: Vec<String>,
    /// `Program data:` payloads, base64-decoded, one entry per line (each
    /// line may carry several space-separated fields).
    pub data: Vec<Vec<Vec<u8>>>,
    /// How it ended.
    pub outcome: FrameOutcome,
}

/// Parsed logs of one transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogFrames {
    /// Frames in invocation order.
    pub frames: Vec<LogFrame>,
    /// Whether the runtime truncated the logs.
    pub truncated: bool,
    /// Lines that did not fit the known grammar. Kept, not dropped, so a
    /// runtime change is visible.
    pub unrecognized: Vec<String>,
}

fn parse_invoke(line: &str) -> Option<(Pubkey, u32)> {
    let rest = line.strip_prefix("Program ")?;
    let (id, rest) = rest.split_once(' ')?;
    let depth = rest.strip_prefix("invoke [")?.strip_suffix(']')?;
    Some((pubkey_from_base58(id).ok()?, depth.parse().ok()?))
}

fn parse_close(line: &str) -> Option<(Pubkey, FrameOutcome)> {
    let rest = line.strip_prefix("Program ")?;
    let (id, rest) = rest.split_once(' ')?;
    let program = pubkey_from_base58(id).ok()?;
    if rest == "success" {
        return Some((program, FrameOutcome::Success));
    }
    rest.strip_prefix("failed: ")
        .map(|reason| (program, FrameOutcome::Failed(reason.to_owned())))
}

impl LogFrames {
    /// Parse a transaction's log messages.
    #[must_use]
    pub fn parse(lines: &[String]) -> Self {
        let mut out = Self::default();
        // Indices into `out.frames` of the currently open invocations.
        let mut stack: Vec<usize> = Vec::new();

        for line in lines {
            if line == "Log truncated" {
                out.truncated = true;
                continue;
            }
            if let Some((program, depth)) = parse_invoke(line) {
                out.frames.push(LogFrame {
                    program,
                    depth,
                    messages: Vec::new(),
                    data: Vec::new(),
                    outcome: FrameOutcome::Incomplete,
                });
                stack.push(out.frames.len() - 1);
                continue;
            }
            let current = stack.last().copied();
            if let Some(message) = line.strip_prefix("Program log: ")
                && let Some(i) = current
            {
                out.frames[i].messages.push(message.to_owned());
                continue;
            }
            if let Some(payload) = line.strip_prefix("Program data: ")
                && let Some(i) = current
            {
                let decoded: Option<Vec<Vec<u8>>> = payload
                    .split(' ')
                    .map(|field| base64::engine::general_purpose::STANDARD.decode(field).ok())
                    .collect();
                if let Some(fields) = decoded {
                    out.frames[i].data.push(fields);
                    continue;
                }
            }
            if let Some((program, outcome)) = parse_close(line)
                && let Some(i) = current
                && out.frames[i].program == program
            {
                out.frames[i].outcome = outcome;
                stack.pop();
                continue;
            }
            if line.starts_with("Program ") && line.contains(" consumed ") {
                continue;
            }
            if line.starts_with("Program return: ") {
                continue;
            }
            out.unrecognized.push(line.clone());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P";
    const B: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";

    fn lines(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn nested_invocations_become_frames_in_pre_order() {
        let logs = LogFrames::parse(&lines(&[
            &format!("Program {A} invoke [1]"),
            "Program log: Instruction: Buy",
            &format!("Program {B} invoke [2]"),
            "Program log: Instruction: Transfer",
            &format!("Program {B} consumed 4645 of 100000 compute units"),
            &format!("Program {B} success"),
            "Program data: AQID BAU=",
            &format!("Program {A} consumed 60000 of 200000 compute units"),
            &format!("Program {A} success"),
        ]));
        assert_eq!(logs.frames.len(), 2);
        assert_eq!(logs.frames[0].depth, 1);
        assert_eq!(logs.frames[1].depth, 2);
        assert_eq!(logs.frames[0].messages, vec!["Instruction: Buy"]);
        assert_eq!(logs.frames[1].messages, vec!["Instruction: Transfer"]);
        assert_eq!(logs.frames[0].data, vec![vec![vec![1, 2, 3], vec![4, 5]]]);
        assert_eq!(logs.frames[0].outcome, FrameOutcome::Success);
        assert!(logs.unrecognized.is_empty());
        assert!(!logs.truncated);
    }

    #[test]
    fn a_failure_is_recorded_and_unclosed_parents_stay_incomplete() {
        let logs = LogFrames::parse(&lines(&[
            &format!("Program {A} invoke [1]"),
            &format!("Program {B} invoke [2]"),
            &format!("Program {B} failed: custom program error: 0x1"),
        ]));
        assert_eq!(
            logs.frames[1].outcome,
            FrameOutcome::Failed("custom program error: 0x1".to_owned())
        );
        assert_eq!(logs.frames[0].outcome, FrameOutcome::Incomplete);
    }

    #[test]
    fn truncation_is_reported() {
        let logs = LogFrames::parse(&lines(&[
            &format!("Program {A} invoke [1]"),
            "Log truncated",
        ]));
        assert!(logs.truncated);
        assert_eq!(logs.frames[0].outcome, FrameOutcome::Incomplete);
    }

    #[test]
    fn unknown_lines_are_kept_not_dropped() {
        let logs = LogFrames::parse(&lines(&["something new from the runtime"]));
        assert_eq!(logs.unrecognized.len(), 1);
    }

    #[test]
    fn invalid_base64_data_is_unrecognized_not_empty() {
        let logs = LogFrames::parse(&lines(&[
            &format!("Program {A} invoke [1]"),
            "Program data: !!!not-base64",
        ]));
        assert!(logs.frames[0].data.is_empty());
        assert_eq!(logs.unrecognized.len(), 1);
    }
}
