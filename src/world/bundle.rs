//! Component [`Bundle`] insertion for spawn and deferred commands.
//!
//! [`BundleWriter`] inserts components immediately for a world spawn. For commands
//! issued directly or from a query, the queue owns the values until flush.

use crate::command::ErasedComponentValue;
use crate::component::ComponentId;
use crate::entity::EntityId;
use crate::world::{World, WorldError};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::any::TypeId;

/// Write one or more components onto an entity through [`BundleWriter`].
pub trait Bundle {
    fn write(self, writer: &mut BundleWriter<'_>) -> Result<(), WorldError>;
}

/// Runtime-assembled bundle of component IDs and owned values.
/// Duplicate indices are rejected on append; target ownership and payload kind are checked
/// during writing. Entries are written in order rather than prevalidated as an atomic batch.
pub struct DynamicBundle {
    entries: Vec<DynamicEntry>,
}

struct DynamicEntry {
    component_id: ComponentId,
    value: Option<Box<dyn ErasedComponentValue>>,
}

impl DynamicBundle {
    /// Empty dynamic bundle.
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Append typed component `T` resolved against `world`'s registry.
    pub fn push<T: 'static>(&mut self, world: &World, value: T) -> Result<(), WorldError> {
        let component_id = world.component_id::<T>()?;
        if world.is_tag_component(&component_id) {
            return Err(WorldError::WrongStorageKind {
                name: alloc::string::String::from("tag components cannot carry values"),
            });
        }
        self.push_entry(component_id, Some(Box::new(value)))
    }

    /// Append tag component without a stored value.
    pub fn push_tag(&mut self, tag: &ComponentId) -> Result<(), WorldError> {
        self.push_entry(tag.clone(), None)
    }

    fn push_entry(
        &mut self,
        component_id: ComponentId,
        value: Option<Box<dyn ErasedComponentValue>>,
    ) -> Result<(), WorldError> {
        if self
            .entries
            .iter()
            .any(|entry| entry.component_id.index() == component_id.index())
        {
            return Err(WorldError::WrongStorageKind {
                name: alloc::string::String::from("duplicate component in dynamic bundle"),
            });
        }
        self.entries.push(DynamicEntry {
            component_id,
            value,
        });
        Ok(())
    }
}

impl Default for DynamicBundle {
    fn default() -> Self {
        Self::new()
    }
}

impl Bundle for DynamicBundle {
    fn write(self, writer: &mut BundleWriter<'_>) -> Result<(), WorldError> {
        for entry in self.entries {
            entry.component_id.validate_owner(writer.world_owner())?;
            if writer.is_tag_component(&entry.component_id) {
                if entry.value.is_some() {
                    return Err(WorldError::WrongStorageKind {
                        name: alloc::string::String::from("tag components cannot carry values"),
                    });
                }
                writer.insert_tag_id(entry.component_id)?;
            } else if let Some(value) = entry.value {
                writer.insert_dynamic(entry.component_id, value)?;
            } else {
                return Err(WorldError::WrongStorageKind {
                    name: alloc::string::String::from("table/sparse components require values"),
                });
            }
        }
        Ok(())
    }
}

/// Writes components to the entity being spawned, either immediately or through commands.
/// If a write fails, the spawn operation handles rollback. Dropping the writer does
/// not undo earlier writes.
pub struct BundleWriter<'w> {
    entity: EntityId,
    target: BundleTarget<'w>,
}

enum BundleTarget<'w> {
    Immediate(&'w mut World),
    Queued(&'w mut crate::command::CommandQueue),
}

impl<'w> BundleWriter<'w> {
    pub(crate) fn new(world: &'w mut World, entity: EntityId) -> Self {
        Self {
            entity,
            target: BundleTarget::Immediate(world),
        }
    }

    // Called immediately after target validation or successful reservation. The writer
    // only borrows the queue: its callback cannot change the allocator or flush commands.
    pub(crate) fn for_validated_target(
        queue: &'w mut crate::command::CommandQueue,
        entity: EntityId,
    ) -> Self {
        Self {
            entity,
            target: BundleTarget::Queued(queue),
        }
    }

    /// Announces that all components of a tuple bundle are inserted next.
    /// Returns false for a bundle that [`World::learn_bundle`] should learn.
    #[inline(always)]
    fn begin(&mut self, bundle: TypeId) -> bool {
        match &mut self.target {
            BundleTarget::Immediate(world) if world.has_tables() => {
                world.place_bundle(self.entity, bundle)
            }
            BundleTarget::Queued(queue) => {
                queue.begin_bundle(bundle);
                true
            }
            _ => true,
        }
    }

    #[cold]
    fn learn(&mut self, bundle: TypeId, types: &[TypeId]) {
        if let BundleTarget::Immediate(world) = &mut self.target {
            world.learn_bundle(bundle, types);
        }
    }

    /// Insert component `T` for the bundle's target entity.
    pub fn insert<T: 'static>(&mut self, value: T) -> Result<(), WorldError> {
        match &mut self.target {
            BundleTarget::Immediate(world) => world.insert(self.entity, value).map(|_| ()),
            BundleTarget::Queued(queue) => queue.enqueue_insert(self.entity, value),
        }
    }

    pub(crate) fn insert_dynamic(
        &mut self,
        component_id: ComponentId,
        value: Box<dyn ErasedComponentValue>,
    ) -> Result<(), WorldError> {
        match &mut self.target {
            BundleTarget::Immediate(world) => world
                .insert_dynamic(self.entity, component_id, value)
                .map(|_| ()),
            BundleTarget::Queued(queue) => {
                queue.enqueue_dynamic_insert(self.entity, component_id.index(), value)
            }
        }
    }

    pub(crate) fn insert_tag_id(&mut self, component_id: ComponentId) -> Result<(), WorldError> {
        match &mut self.target {
            BundleTarget::Immediate(world) => world.add_tag_id(self.entity, component_id),
            BundleTarget::Queued(queue) => queue.enqueue_tag(self.entity, component_id.index()),
        }
    }

    pub(crate) fn world_owner(&self) -> &crate::world::WorldOwner {
        match &self.target {
            BundleTarget::Immediate(world) => world.owner(),
            BundleTarget::Queued(queue) => queue.owner(),
        }
    }

    pub(crate) fn is_tag_component(&self, component_id: &ComponentId) -> bool {
        match &self.target {
            BundleTarget::Immediate(world) => world.is_tag_component(component_id),
            BundleTarget::Queued(queue) => queue.is_tag_component(component_id.index()),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_entity(&self) -> EntityId {
        self.entity
    }

    #[cfg(test)]
    pub(crate) fn test_world(&mut self) -> &mut World {
        match &mut self.target {
            BundleTarget::Immediate(world) => world,
            BundleTarget::Queued(_) => panic!("query bundle writer has no world"),
        }
    }
}

macro_rules! impl_bundle_tuple {
    ($($name:ident),+) => {
        #[allow(non_snake_case)]
        impl<$($name: 'static),+> Bundle for ($($name,)+) {
            fn write(self, writer: &mut BundleWriter<'_>) -> Result<(), WorldError> {
                if !writer.begin(TypeId::of::<Self>()) {
                    writer.learn(TypeId::of::<Self>(), &[$(TypeId::of::<$name>()),+]);
                }
                let ($($name,)+) = self;
                $(writer.insert($name)?;)+
                Ok(())
            }
        }
    };
}

impl_bundle_tuple!(A);
impl_bundle_tuple!(A, B);
impl_bundle_tuple!(A, B, C);
impl_bundle_tuple!(A, B, C, D);
impl_bundle_tuple!(A, B, C, D, E);
impl_bundle_tuple!(A, B, C, D, E, F);
impl_bundle_tuple!(A, B, C, D, E, F, G);
impl_bundle_tuple!(A, B, C, D, E, F, G, H);
impl_bundle_tuple!(A, B, C, D, E, F, G, H, I);
impl_bundle_tuple!(A, B, C, D, E, F, G, H, I, J);
impl_bundle_tuple!(A, B, C, D, E, F, G, H, I, J, K);
impl_bundle_tuple!(A, B, C, D, E, F, G, H, I, J, K, L);
impl_bundle_tuple!(A, B, C, D, E, F, G, H, I, J, K, L, M);
impl_bundle_tuple!(A, B, C, D, E, F, G, H, I, J, K, L, M, N);
impl_bundle_tuple!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O);
impl_bundle_tuple!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::world::WorldBuilder;
    use alloc::vec;

    #[derive(Clone, Copy)]
    struct Health(i32);

    #[derive(Clone, Copy)]
    struct Marker;

    #[test]
    fn dynamic_bundle_default_and_write_validation_errors() {
        assert_eq!(DynamicBundle::default().entries.len(), 0);
        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Marker>(ComponentOptions::tag())
            .expect("tag");
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("health");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");

        let mut tag_with_value = DynamicBundle::new();
        tag_with_value.push_tag(&tag).expect("tag");
        tag_with_value.entries[0].value = Some(Box::new(Health(1)));
        assert!(matches!(
            tag_with_value.write(&mut BundleWriter::new(&mut world, entity)),
            Err(WorldError::WrongStorageKind { .. })
        ));

        let health_id = world.component_id::<Health>().expect("health");
        let mut missing_value = DynamicBundle::new();
        missing_value.push_entry(health_id, None).expect("entry");
        assert!(matches!(
            missing_value.write(&mut BundleWriter::new(&mut world, entity)),
            Err(WorldError::WrongStorageKind { .. })
        ));
    }

    #[test]
    fn deferred_bundle_writer_queues_inserts() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("health");
        let mut world = builder.build().expect("build");
        let entity = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        world
            .commands()
            .unwrap()
            .insert_bundle(entity, (Health(3),))
            .expect("queue");
        assert!(world.has_pending_commands());
    }

    #[test]
    fn deferred_dynamic_bundle_queues_validated_erased_value() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("health");
        let mut world = builder.build().expect("world");
        let health = world.component_id::<Health>().expect("id");
        let entity = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        let mut dynamic = DynamicBundle::new();
        dynamic
            .push_entry(health, Some(Box::new(Health(7))))
            .expect("entry");
        world
            .commands()
            .unwrap()
            .insert_bundle(entity, dynamic)
            .expect("deferred dynamic");

        let mut wrong = DynamicBundle::new();
        wrong
            .push_entry(
                world.component_id::<Health>().expect("health id"),
                Some(Box::new(7_u32)),
            )
            .expect("wrong entry");
        assert!(matches!(
            world.commands().unwrap().insert_bundle(entity, wrong),
            Err(WorldError::WrongStorageKind { .. })
        ));

        world.discard_commands().expect("release reservation");
        let health = world.component_id::<Health>().expect("health id");
        let mut wrong = DynamicBundle::new();
        wrong.push_entry(health, Some(Box::new(7_u32))).unwrap();
        assert!(matches!(
            world.commands().unwrap().insert_bundle(entity, wrong),
            Err(WorldError::StaleEntity { entity: stale }) if stale == entity
        ));
        assert!(!world.has_pending_commands());
    }

    #[test]
    fn tuple_bundle_writes_components() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("health");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        (Health(4),)
            .write(&mut BundleWriter::new(&mut world, entity))
            .expect("tuple");
        assert_eq!(
            world.get::<Health>(entity).expect("get").map(|h| h.0),
            Some(4)
        );
    }

    #[test]
    fn a_bundle_that_runs_out_of_ticks_leaves_no_row_behind() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::table())
            .expect("health");
        builder
            .register_component::<Marker>(ComponentOptions::table())
            .expect("marker");
        let mut world = builder.build().expect("build");
        for value in 0..3 {
            world.spawn_bundle((Health(value), Marker)).expect("spawn");
        }
        let last = crate::time::ChangeTick::from_raw(u64::MAX - 1);
        world.set_change_tick_for_test(last);
        assert!(world.spawn_bundle((Health(3), Marker)).is_err());
        assert_eq!(world.entity_ids().count(), 3);
        for entity in world.entity_ids().collect::<Vec<_>>() {
            assert!(world.get::<Marker>(entity).expect("live").is_some());
        }
    }

    #[test]
    fn query_bundle_writer_validates_and_enqueues_all_component_shapes() {
        let mut builder = WorldBuilder::new();
        let health = builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("health");
        let marker = builder
            .register_component::<Marker>(ComponentOptions::tag())
            .expect("marker");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("entity");
        let mut queue = crate::command::CommandQueue::configured(
            world.owner.clone(),
            vec![
                (Some(core::any::TypeId::of::<Health>()), false),
                (None, true),
            ],
            Default::default(),
        );

        world.ensure_command_target(entity).unwrap();
        let mut writer = BundleWriter::for_validated_target(&mut queue, entity);
        assert_eq!(writer.test_entity(), entity);
        assert!(writer.world_owner().same(world.owner()));
        assert!(!writer.is_tag_component(&health));
        assert!(writer.is_tag_component(&marker));
        writer.insert(Health(1)).expect("typed insert");
        writer
            .insert_dynamic(health, Box::new(Health(2)))
            .expect("dynamic insert");
        writer.insert_tag_id(marker).expect("tag insert");

        world.despawn(entity).unwrap();
        assert!(matches!(
            world
                .commands()
                .unwrap()
                .insert_bundle(entity, (Health(3),)),
            Err(WorldError::StaleEntity { .. })
        ));
    }

    #[test]
    #[should_panic(expected = "query bundle writer has no world")]
    fn query_bundle_test_world_rejects_world_access() {
        let mut world = WorldBuilder::new().build().expect("world");
        let entity = world.spawn().expect("entity");
        let mut queue = crate::command::CommandQueue::configured(
            world.owner.clone(),
            vec![],
            Default::default(),
        );
        world.ensure_command_target(entity).unwrap();
        BundleWriter::for_validated_target(&mut queue, entity).test_world();
    }
}
