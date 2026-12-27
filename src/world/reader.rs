//! Reads of one component type across many entities.

use core::any::type_name;
use core::cell::Cell;
use core::marker::PhantomData;

use super::{World, WorldError};
use crate::entity::EntityId;
use crate::storage::TypedSparseStorage;

/// Reads component `T` by entity, with the component's storage looked up once.
///
/// Create one with [`World::reader`] when you already have entity IDs. The reader
/// borrows the world immutably. Returned references borrow the world directly,
/// so they can outlive the reader but must expire before the next mutable borrow.
///
/// The reader caches a table column for the duration of `'w`, making it invariant
/// in `'w`. Borrow the reader for a shorter lifetime rather than shortening `'w`.
pub struct ComponentReader<'w, T: 'static> {
    world: &'w World,
    storage: Storage<'w, T>,
    // Keep the exact registered type even when T is a function pointer subtype.
    invariant: PhantomData<fn(T) -> T>,
}

enum Storage<'w, T: 'static> {
    Sparse(&'w TypedSparseStorage<T>),
    Table {
        index: u32,
        /// Reuse the column while successive entities belong to the same archetype.
        last: Cell<(u32, &'w [T])>,
    },
    Tag,
}

impl World {
    /// Resolve `T` once for repeated reads by entity ID.
    ///
    /// An unregistered type returns [`WorldError::UnregisteredComponent`] here,
    /// before any entity is checked. For a single lookup, use [`World::get`].
    ///
    /// ```
    /// use moirai::{ComponentOptions, WorldBuilder};
    /// struct Health(u32);
    /// let mut builder = WorldBuilder::new();
    /// builder.register_component::<Health>(ComponentOptions::sparse()).unwrap();
    /// let mut world = builder.build().unwrap();
    /// let player = world.spawn().unwrap();
    /// let scenery = world.spawn().unwrap();
    /// world.insert(player, Health(80)).unwrap();
    /// let health = world.reader::<Health>().unwrap();
    /// assert_eq!(health.get(player).unwrap().map(|h| h.0), Some(80));
    /// assert!(health.get(scenery).unwrap().is_none());
    /// ```
    pub fn reader<T: 'static>(&self) -> Result<ComponentReader<'_, T>, WorldError> {
        let index = self.component_index::<T>()?;
        let storage = if self.registry.entry_is_tag(index) {
            Storage::Tag
        } else if self.registry.entry_is_table(index) {
            Storage::Table {
                index: index as u32,
                last: Cell::new((u32::MAX, &[])),
            }
        } else {
            Storage::Sparse(
                self.typed_sparse_store::<T>(index)
                    .ok_or_else(|| super::wrong_storage(type_name::<T>()))?,
            )
        };
        Ok(ComponentReader {
            world: self,
            storage,
            invariant: PhantomData,
        })
    }
}

impl<'w, T: 'static> ComponentReader<'w, T> {
    /// Read a live entity's value, returning `None` for absent components and
    /// for tags regardless of membership. Use [`World::has_tag`] to test a tag.
    ///
    /// IDs from another world return [`WorldError::EntityOwnerMismatch`]. A queued
    /// spawn returns [`WorldError::EntityNotLive`] until flush. A despawned ID
    /// returns [`WorldError::StaleEntity`] even if its slot has since been reused.
    #[inline]
    pub fn get(&self, entity: EntityId) -> Result<Option<&'w T>, WorldError> {
        self.world.ensure_live_access(entity)?;
        Ok(match &self.storage {
            Storage::Sparse(store) => store.get(entity),
            Storage::Table { index, last } => self.table_value(entity, *index, last),
            Storage::Tag => None,
        })
    }

    #[inline]
    fn table_value(
        &self,
        entity: EntityId,
        index: u32,
        last: &Cell<(u32, &'w [T])>,
    ) -> Option<&'w T> {
        let (archetype, row) = self.world.archetypes.locate(entity.slot())?;
        let (known, mut values) = last.get();
        if known != archetype {
            values = self.column(archetype, index)?;
            last.set((archetype, values));
        }
        values.get(row)
    }

    #[inline(never)]
    fn column(&self, archetype: u32, index: u32) -> Option<&'w [T]> {
        let archetypes = &self.world.archetypes;
        archetypes.column_values(archetype, archetypes.column_of(archetype, index)?)
    }
}

#[cfg(test)]
mod tests {
    use crate::component::ComponentOptions;
    use crate::world::{WorldBuilder, WorldError};

    #[derive(Debug, PartialEq)]
    struct Sparse(u32);
    #[derive(Debug, PartialEq)]
    struct Table(u32);
    struct Wide(u32);
    struct Missing;
    struct Tag;

    #[test]
    fn reader_agrees_with_get() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Sparse>(ComponentOptions::sparse())
            .expect("sparse");
        builder
            .register_component::<Table>(ComponentOptions::table())
            .expect("table");
        builder
            .register_component::<Wide>(ComponentOptions::table())
            .expect("wide");
        let tag = builder
            .register_component::<Tag>(ComponentOptions::tag())
            .unwrap();
        let mut world = builder.build().expect("world");
        let both = world.spawn().expect("both");
        world.add_tag(both, &tag).unwrap();
        world.insert(both, Sparse(1)).expect("sparse value");
        world.insert(both, Table(2)).expect("table value");
        let empty = world.spawn().expect("empty");
        let wide = world.spawn_bundle((Wide(3), Table(4))).expect("wide");
        let other = world.spawn_bundle((Wide(5),)).expect("other");
        let dead = world.spawn().expect("dead");
        world.despawn(dead).expect("despawn");
        let reserved = world.commands().unwrap().spawn().unwrap();
        let foreign = WorldBuilder::new().build().unwrap().spawn().unwrap();

        let (sparse, table) = (
            world.reader::<Sparse>().expect("sparse reader"),
            world.reader::<Table>().expect("table reader"),
        );
        assert_eq!(sparse.get(both), Ok(Some(&Sparse(1))));
        assert_eq!(table.get(both), Ok(Some(&Table(2))));
        assert_eq!(sparse.get(empty), Ok(None));
        assert_eq!(table.get(empty), Ok(None));
        let wides = world.reader::<Wide>().expect("wide reader");
        for id in [both, wide, other, wide, empty, both, other, both, wide] {
            assert_eq!(table.get(id), world.get::<Table>(id));
            assert_eq!(
                wides.get(id).unwrap().map(|value| value.0),
                world.get::<Wide>(id).unwrap().map(|value| value.0)
            );
        }
        assert_eq!(table.get(wide), Ok(Some(&Table(4))));
        let tags = world.reader::<Tag>().unwrap();
        assert!(tags.get(both).unwrap().is_none());
        assert!(tags.get(empty).unwrap().is_none());
        for id in [dead, reserved, foreign] {
            assert_eq!(sparse.get(id), world.get::<Sparse>(id));
            assert_eq!(table.get(id), world.get::<Table>(id));
            assert!(tags.get(id).is_err());
        }
        assert!(matches!(
            world.reader::<Missing>().err(),
            Some(WorldError::UnregisteredComponent { .. })
        ));
    }
}
