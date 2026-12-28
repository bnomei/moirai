//! Moirai is a single-threaded, `no_std + alloc` entity-component-system library.
//!
//! Import [`prelude`] for the types commonly used in systems. The crate root also
//! exports builders and error types. Look in the individual modules for specialized
//! helpers such as [`world::BundleWriter`].
//!
//! # Learn by example
//!
//! The runnable [`examples`] take you from your first app through scheduling,
//! queries, and deterministic replay.
//!
//! For one entity, use [`World::get`]. If you already have a list of entity IDs,
//! use [`World::reader`] to resolve the component once. To find matching entities
//! across repeated runs, [prepare a query](examples::tier_c::c01_prepared_queries).
//!
//! # Privacy boundary
//!
//! Internal modules are not reachable from downstream crates:
//!
//! ```compile_fail
//! use moirai::entity::allocator;
//! ```
//!
//! ```compile_fail
//! use moirai::storage;
//! ```
//!
//! ```compile_fail
//! use moirai::component::registry;
//! ```

#![no_std]
#![cfg_attr(not(feature = "unsafe-downcast"), forbid(unsafe_code))]
#![cfg_attr(feature = "unsafe-downcast", deny(unsafe_code))]

extern crate alloc;

#[cfg(feature = "std")]
extern crate std;

mod app;
mod command;
pub mod diagnostics;
#[cfg_attr(feature = "unsafe-downcast", allow(unsafe_code))]
mod downcast;
pub mod event;
pub mod examples;
mod hash;
mod operation;
pub mod prelude;
pub mod query;
mod resource;
mod revision;
pub mod schedule;
pub mod state;
mod storage;
mod time;

#[cfg(feature = "bench-internals")]
#[doc(hidden)]
pub mod bench_internals;

mod entity;

pub mod component;
pub mod math;
pub mod world;

#[cfg(feature = "testkit")]
pub mod testkit;

pub use app::{App, AppBuilder, AppError, AppFault, BuildError};
pub use component::{ComponentId, ComponentOptions, StorageKind};
pub use entity::EntityId;
pub use event::{
    ComponentAdded, ComponentRemoved, EventId, EventOptions, EventReader, EventReaderStart,
    EventRegistrationError, EventRetention,
};
pub use math::Q16;
pub use operation::StageOperation;
pub use query::{
    ExactIdPolicy, PreparedQuery1, PreparedQuery2, Query1, Query2, QueryCommands, QueryCursor,
    QueryEffects, QueryError, QueryPolicy, QuerySpec, QueryWindow,
};
pub use revision::{Revision, RevisionExhausted, RevisionKey};
pub use schedule::stage;
pub use schedule::{
    Condition, ConditionError, FlushMode, Schedule, ScheduleBuilder, ScheduleError, StageId,
    System, SystemId, SystemInitContext, SystemSet, UpdatePlan,
};
pub use state::{apply, on_enter, on_exit, on_transition, State, StateError};
pub use time::{
    ChangeTick, FixedConfig, FixedDebtCoalesced, FixedDebtDropped, FixedDebtPolicy, FixedStep,
    WorldTick,
};
pub use world::{
    Bundle, Commands, ComponentReader, DenseEntityScratch, DynamicBundle, EntityScratchError,
    World, WorldBuilder, WorldError,
};
