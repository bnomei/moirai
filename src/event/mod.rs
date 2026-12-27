//! Typed event registration, retention policy, and independent readers.
//!
//! Ordinary events are registered through [`EventOptions`] and read with [`EventReader`].
//! Component addition and removal emit [`ComponentAdded`] and [`ComponentRemoved`] by default.
//! Set the [world default](crate::WorldBuilder::component_lifecycle_events) before registration
//! or [override it per component](crate::ComponentOptions::with_lifecycle_events). Enabled
//! channels retain events through the Update operation even before a reader opens.

mod component;
mod queue;
mod registry;

pub use component::{ComponentAdded, ComponentRemoved};
pub use queue::{EventReader, EventReaderStart};
pub use registry::{EventId, EventOptions, EventRegistrationError, EventRetention};

pub(crate) use component::{ComponentLifecycleRegistry, LifecycleKind};
pub(crate) use queue::EventStorage;
pub(crate) use registry::EventRegistry;
