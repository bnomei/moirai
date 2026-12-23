//! # B03 — Broadcast typed events
//!
//! **Goal:** send events to an independent reader in insertion order.
//!
//! ```
//! use moirai::event::{EventOptions, EventReaderStart};
//! use moirai::world::WorldBuilder;
//!
//! #[derive(Clone, Debug, PartialEq)]
//! struct Damage(u16);
//!
//! let mut builder = WorldBuilder::new();
//! builder.add_event::<Damage>(EventOptions::manual()).unwrap();
//! let mut world = builder.build().unwrap();
//! let mut reader = world.event_reader::<Damage>(EventReaderStart::OldestRetained).unwrap();
//!
//! world.send(Damage(2)).unwrap();
//! world.send(Damage(5)).unwrap();
//!
//! assert_eq!(world.read_event(&mut reader).unwrap(), Some(&Damage(2)));
//! assert_eq!(world.read_event(&mut reader).unwrap(), Some(&Damage(5)));
//! assert_eq!(world.read_event(&mut reader).unwrap(), None);
//! ```
//!
//! Event registration fixes retention and payload type. Each reader owns its cursor,
//! while cloned payloads let multiple readers observe the same broadcast safely.
//!
//! ## Observe only selected components
//!
//! By default, every component gets addition and removal channels. If you only need
//! to know when an entity becomes inactive, disable the default and opt the tag back in.
//!
//! ```
//! use moirai::{ComponentOptions, EventReaderStart, WorldBuilder, WorldError};
//!
//! struct Position(i32);
//! struct Inactive;
//!
//! let mut builder = WorldBuilder::new();
//! builder.component_lifecycle_events(false);
//! builder.register_component::<Position>(ComponentOptions::table()).unwrap();
//! let inactive = builder.register_component::<Inactive>(
//!     ComponentOptions::tag().with_lifecycle_events(true),
//! ).unwrap();
//! let mut world = builder.build().unwrap();
//! let entity = world.spawn().unwrap();
//! world.insert(entity, Position(3)).unwrap();
//! world.add_tag(entity, &inactive).unwrap();
//!
//! let start = EventReaderStart::OldestRetained;
//! let mut reader = world.on_add_reader::<Inactive>(start).unwrap();
//! assert_eq!(world.read_event(&mut reader).unwrap().unwrap().entity, entity);
//! assert!(matches!(world.on_add_reader::<Position>(start),
//!     Err(WorldError::ComponentLifecycleEventsDisabled { .. })));
//! assert_eq!(world.get::<Position>(entity).unwrap().unwrap().0, 3);
//! ```
//!
//! The default applies when each component is registered. Query change detection
//! and ordinary events such as `Damage` are independent of these channels.
//!
//! **Next:** [`b04_fixed_timestep`](super::b04_fixed_timestep).
