//! Deterministic replay, step records, drivers, and report comparison for host tests.
//!
//! Run an existing [`App`](crate::app::App) with [`replay_app`], or build a host [`ReplayDriver`]
//! from a seed with [`run_replay`]. The host supplies deterministic behavior and `S: Eq`
//! snapshots of the state to compare; the testkit does not inspect type-erased world state.
//!
//! Learn the full replay flow in [`crate::examples::tier_d::d05_deterministic_replay`].

mod app;
mod config;
mod driver;
mod error;
mod record;
mod replay;
mod report;
mod step;

pub use app::replay_app;
pub use config::{CapturePolicy, ReplayConfig, ReplayConfigError};
pub use driver::ReplayDriver;
pub use error::ReplayRunError;
pub use record::{MetricSample, StepRecord, StepSnapshot};
pub use replay::{reports_match, run_replay};
pub use report::{ReplayFailure, ReplayReport};
pub use step::{StepIndex, StepIndexError};
