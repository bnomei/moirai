//! Shared stage-operation classification for schedule, event retention, and frame cleanup.
//!
//! [`StageOperation`] partitions Update and Render passes so frame-scoped events and flush policy
//! can target the correct host operation.

/// The [`crate::App`] operation associated with a stage, frame event channel, or command context.
#[allow(dead_code)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum StageOperation {
    /// Simulation pass driven by [`crate::App::update`], including fixed substeps.
    Update,
    /// Presentation pass driven by [`crate::App::render`].
    Render,
}
