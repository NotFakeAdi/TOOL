//! Trading modes.

/// How far an intent may travel down the pipeline.
///
/// Every mode runs risk and fee policy for real; they differ only in where the
/// pipeline stops. `Live` alone reaches the network with a signature, and is
/// additionally gated by an operator arm (see the engine's live gate).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Mode {
    /// Emits nothing.
    #[default]
    Off,
    /// Runs every stage through the journal, then stops: no signature leaves
    /// the process and no network submission happens.
    Paper,
    /// As paper, plus `simulateTransaction` of the built message against the
    /// cluster, so costs and failures are measured rather than assumed.
    Simulate,
    /// Signs and submits.
    Live,
}

impl Mode {
    /// Whether intents in this mode are evaluated at all.
    #[must_use]
    pub const fn active(self) -> bool {
        !matches!(self, Self::Off)
    }
}
