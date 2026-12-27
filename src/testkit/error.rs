//! Errors returned by app and driver replays.

use super::step::StepIndex;

/// Replay failure from a step callback, an incorrect step record, or index overflow.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ReplayRunError<E> {
    /// Underlying host, driver, or app error from the current replay step.
    Source(E),
    /// Checked [`StepIndex`](super::step::StepIndex) overflow while advancing the replay loop.
    StepOverflow,
    /// The driver returned a record for a different step than requested.
    StepMismatch {
        reported: StepIndex,
        expected: StepIndex,
    },
}
