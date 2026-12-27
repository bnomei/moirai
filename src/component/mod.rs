//! Component registration, storage policy, and dense registry-local handles.
//!
//! [`ComponentOptions`] selects storage and tag semantics at registration time and can
//! override the world's default for component addition and removal events.
//! [`ComponentId`] identifies a registered component within one world.

mod options;
mod registry;

pub use options::{ComponentOptions, StorageKind};
pub(crate) use registry::{
    type_bits, ComponentEntry, ComponentKind, ComponentRegistry, TypeDirectory,
};
pub use registry::{ComponentId, RegistrationError};
