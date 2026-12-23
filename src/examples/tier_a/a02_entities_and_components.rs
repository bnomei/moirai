//! # A02 — Register components and spawn entities
//!
//! **Goal:** define the world's schema before storing typed component values.
//!
//! ```
//! use moirai::component::ComponentOptions;
//! use moirai::world::WorldBuilder;
//!
//! #[derive(Debug, PartialEq)]
//! struct Position { x: i32, y: i32 }
//!
//! let mut builder = WorldBuilder::new();
//! builder
//!     .register_component::<Position>(ComponentOptions::sparse())
//!     .expect("register Position");
//! let mut world = builder.build().expect("build world");
//!
//! let entity = world.spawn().expect("spawn entity");
//! world.insert(entity, Position { x: 3, y: 4 }).expect("insert");
//!
//! assert!(world.is_alive(entity));
//! assert_eq!(world.get::<Position>(entity).unwrap(), Some(&Position { x: 3, y: 4 }));
//!
//! let other = world.spawn().expect("spawn without a position");
//! let positions = world.reader::<Position>().unwrap();
//! assert_eq!(positions.get(entity).unwrap().unwrap().x, 3);
//! assert_eq!(positions.get(other).unwrap(), None);
//! ```
//!
//! Registration fixes each component's storage policy before the world starts.
//! [`World::reader`](crate::World::reader) reuses that storage lookup across IDs.
//! Each read still checks the entity's world and generation. A live entity without
//! a position returns `Ok(None)`; a despawned entity returns an error.
//!
//! **Next:** [`a03_bundles_and_tags`](super::a03_bundles_and_tags).
