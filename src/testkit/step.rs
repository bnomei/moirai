//! Checked replay step indexing for finite deterministic runs.

/// Replay step index with checked advancement. Public replay loops begin at zero.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct StepIndex(u32);

/// Checked replay step index overflow.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct StepIndexError;

impl StepIndex {
    /// First replay step in every finite run.
    pub const FIRST: Self = Self(0);

    /// Underlying step counter used by replay loops and driver contracts.
    pub fn raw(self) -> u32 {
        self.0
    }

    /// Advance to the next checked replay step or return [`StepIndexError`] on overflow.
    pub fn next(self) -> Result<Self, StepIndexError> {
        let next = self.0.checked_add(1).ok_or(StepIndexError)?;
        Ok(Self(next))
    }

    /// Construct an index from any `u32`; this does not change a replay loop's starting step.
    /// Use [`Self::next`] for checked advancement.
    pub fn from_raw(raw: u32) -> Self {
        Self(raw)
    }
}
