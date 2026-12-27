//! Host-owned replay driver contract for [`run_replay`](super::replay::run_replay).

use super::record::StepRecord;
use super::step::StepIndex;

/// Host-supplied simulation driver for replay; the host is responsible for determinism.
pub trait ReplayDriver {
    /// State selected by the host for equality comparison between reports.
    type Snapshot: Eq;
    /// Error returned when the fixture cannot complete the requested step.
    type Error;

    /// Advance one replay step and return a [`StepRecord`] whose [`StepRecord::step`] matches
    /// `step`. A mismatch is rejected by `run_replay`.
    fn step(&mut self, step: StepIndex) -> Result<StepRecord<Self::Snapshot>, Self::Error>;
}
