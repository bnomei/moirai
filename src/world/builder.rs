//! Checked [`World`] schema construction.
//!
//! Registers components, resources, state, and events, then materializes sparse stores,
//! archetype column factories, and lifecycle event channels in [`WorldBuilder::build`].

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::any::{Any, TypeId};

use crate::component::{
    ComponentId, ComponentOptions, ComponentRegistry, RegistrationError, StorageKind,
};
use crate::event::{
    ComponentLifecycleRegistry, EventId, EventOptions, EventRegistrationError, EventRegistry,
    EventStorage,
};
use crate::resource::ResourceStore;
use crate::state::State;
use crate::storage::{table_column_factory, ArchetypeStorage, SparseStore, TableColumnFactory};
use crate::world::{World, WorldError, WorldEvents, WorldOwner};

type ResourceRegistrar = fn(&mut ResourceStore);
type StateInstaller = Box<dyn FnOnce(&mut World) -> Result<(), WorldError>>;

enum ResourceSeeder {
    Value(Box<dyn Any>),
    DeferredState(StateInstaller),
}

enum ComponentFactory {
    Sparse(fn() -> SparseStore),
    Table(TableColumnFactory),
}

struct ResourceSeed {
    type_id: TypeId,
    seed: ResourceSeeder,
}

fn map_lifecycle_registration_error(error: EventRegistrationError) -> RegistrationError {
    match error {
        EventRegistrationError::TypeConflict {
            name,
            existing,
            requested,
        } => RegistrationError::NameConflict {
            name,
            existing,
            requested,
        },
        EventRegistrationError::InvalidCapacity => RegistrationError::UnsupportedStorage {
            name: alloc::string::String::from("component lifecycle event"),
            detail: alloc::string::String::from("invalid lifecycle event capacity"),
        },
    }
}

/// Authoring surface for a validated [`World`] schema.
pub struct WorldBuilder {
    owner: WorldOwner,
    registry: ComponentRegistry,
    sparse_factories: Vec<Option<fn() -> SparseStore>>,
    table_factories: Vec<Option<TableColumnFactory>>,
    resource_registrars: Vec<ResourceRegistrar>,
    resource_seeds: Vec<ResourceSeed>,
    event_registry: EventRegistry,
    lifecycle_registry: ComponentLifecycleRegistry,
}

impl WorldBuilder {
    /// Empty builder with a fresh world owner token.
    pub fn new() -> Self {
        Self {
            owner: WorldOwner::new(),
            registry: ComponentRegistry::new(),
            sparse_factories: Vec::new(),
            table_factories: Vec::new(),
            resource_registrars: Vec::new(),
            resource_seeds: Vec::new(),
            event_registry: EventRegistry::new(),
            lifecycle_registry: ComponentLifecycleRegistry::new(),
        }
    }

    /// Register typed component `T` with `options` and wire lifecycle events.
    pub fn register_component<T: 'static>(
        &mut self,
        options: ComponentOptions,
    ) -> Result<ComponentId, RegistrationError> {
        self.register_component_named::<T>(None, options)
    }

    /// Register typed component `T` with an optional debug name.
    pub fn register_component_named<T: 'static>(
        &mut self,
        name: Option<&str>,
        options: ComponentOptions,
    ) -> Result<ComponentId, RegistrationError> {
        let id = self
            .registry
            .register_typed::<T>(&self.owner, name, options)?;
        let factory = if options.storage() == StorageKind::Sparse {
            ComponentFactory::Sparse(if options.is_tag() {
                SparseStore::new_tag
            } else {
                SparseStore::new_typed::<T>
            })
        } else {
            ComponentFactory::Table(table_column_factory::<T>())
        };
        self.finish_component(id, factory)
    }

    /// Register an untyped tag component identified by `name`.
    pub fn register_tag(&mut self, name: &str) -> Result<ComponentId, RegistrationError> {
        let id = self
            .registry
            .register_untyped(&self.owner, name, ComponentOptions::tag())?;
        self.finish_component(id, ComponentFactory::Sparse(SparseStore::new_tag))
    }

    /// Reserve a resource slot for `R` without seeding an initial value.
    pub fn register_resource<R: 'static>(&mut self) {
        self.resource_registrars.push(|store| {
            store.register::<R>();
        });
    }

    /// Reserve [`State<S>`](crate::state::State) without seeding an initial value.
    pub fn register_state<S: Eq + 'static>(&mut self) {
        self.resource_registrars
            .push(ResourceStore::register_state::<S>);
    }

    /// Registers `R` and installs `value` when the world is built.
    ///
    /// Repeated seeds for the same resource type are last-call-wins.
    pub fn insert_resource<R: 'static>(&mut self, value: R) -> &mut Self {
        self.replace_resource_seed::<R>(ResourceSeeder::Value(Box::new(value)));
        self
    }

    /// Registers `State<S>` and installs its initial value when the world is built.
    ///
    /// Repeated seeds for the same state type are last-call-wins.
    pub fn insert_state<S: Eq + 'static>(&mut self, initial: S) -> &mut Self {
        self.replace_resource_seed::<State<S>>(ResourceSeeder::DeferredState(Box::new(
            move |world| {
                world.insert_resource(State::new(initial))?;
                Ok(())
            },
        )));
        self
    }

    /// Register manual or frame-scoped event channel `E`.
    pub fn add_event<E: Clone + 'static>(
        &mut self,
        options: EventOptions,
    ) -> Result<EventId, EventRegistrationError> {
        self.event_registry.register::<E>(&self.owner, options)
    }

    /// Materialize storage, resources, events, and seeded values into a [`World`].
    pub fn build(self) -> Result<World, WorldError> {
        // The original full-span factory lookup rejected a registry whose u32 IDs wrapped.
        assert_eq!(
            self.registry.len(),
            self.sparse_factories.len().max(self.table_factories.len())
        );
        let sparse_stores = self
            .sparse_factories
            .into_iter()
            .map(|factory| factory.map_or_else(SparseStore::new_empty, |make| make()))
            .collect();
        let archetypes = ArchetypeStorage::new(self.table_factories);
        let mut resources = ResourceStore::new();
        for registrar in self.resource_registrars {
            registrar(&mut resources);
        }
        let storage = EventStorage::from_retentions(self.event_registry.retentions());
        let events = WorldEvents {
            registry: self.event_registry,
            storage,
            lifecycle: self.lifecycle_registry,
        };
        let mut world = World::from_parts(
            self.owner,
            self.registry.seal(),
            sparse_stores,
            archetypes,
            resources,
            events,
        );
        for seed in self.resource_seeds {
            match seed.seed {
                ResourceSeeder::DeferredState(install) => install(&mut world)?,
                ResourceSeeder::Value(value) => {
                    // Registrars ran first; no scope or mutation can precede seeding.
                    let index = world
                        .resources
                        .index_of(seed.type_id)
                        .expect("registered seed");
                    let tick = world.issue_change_tick()?;
                    world.resources.seed_vacant_at(index, value, tick);
                }
            }
        }
        Ok(world)
    }

    fn finish_component(
        &mut self,
        id: ComponentId,
        factory: ComponentFactory,
    ) -> Result<ComponentId, RegistrationError> {
        let index = id.index();
        match factory {
            ComponentFactory::Sparse(make) => {
                Self::set_factory(&mut self.sparse_factories, index, make)
            }
            ComponentFactory::Table(make) => {
                Self::set_factory(&mut self.table_factories, index, make)
            }
        }
        self.lifecycle_registry
            .register_component(&mut self.event_registry, &self.owner, index)
            .map_err(map_lifecycle_registration_error)?;
        Ok(id)
    }

    fn set_factory<F: Copy>(slots: &mut Vec<Option<F>>, index: usize, factory: F) {
        // Keep holes below the last real factory; an exact repeat must not truncate the tail.
        if slots.len() <= index {
            slots.resize(index + 1, None);
        }
        slots[index] = Some(factory);
    }

    fn replace_resource_seed<R: 'static>(&mut self, seed: ResourceSeeder) {
        let type_id = TypeId::of::<R>();
        if let Some(existing) = self
            .resource_seeds
            .iter_mut()
            .find(|existing| existing.type_id == type_id)
        {
            existing.seed = seed;
        } else {
            self.register_resource::<R>();
            self.resource_seeds.push(ResourceSeed { type_id, seed });
        }
    }
}

impl Default for WorldBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl WorldBuilder {
    pub(crate) fn owner_for_test(&self) -> WorldOwner {
        self.owner.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::event::{EventOptions, EventReaderStart};
    use crate::operation::StageOperation;

    #[test]
    fn default_builder_constructs() {
        let _ = WorldBuilder::default();
    }

    #[test]
    fn table_component_and_manual_event_build_storage_factories() {
        struct TableValue;
        #[derive(Clone)]
        struct Tick;

        let mut builder = WorldBuilder::new();
        builder
            .register_component::<TableValue>(ComponentOptions::table())
            .expect("table");
        builder
            .add_event::<Tick>(EventOptions::manual())
            .expect("event");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, TableValue).expect("insert");
        world.send(Tick).expect("tick");
        world.clear_frame_events(StageOperation::Update);

        let start = EventReaderStart::OldestRetained;
        let mut added = world.on_add_reader::<TableValue>(start).expect("added");
        let mut ticks = world.event_reader::<Tick>(start).expect("ticks");
        assert!(world.read_event(&mut added).expect("read added").is_none());
        assert!(world.read_event(&mut ticks).expect("read tick").is_some());
    }

    #[test]
    fn lifecycle_registration_error_mapping() {
        assert!(matches!(
            map_lifecycle_registration_error(EventRegistrationError::TypeConflict {
                name: alloc::string::String::from("Added"),
                existing: alloc::string::String::from("a"),
                requested: alloc::string::String::from("b"),
            }),
            RegistrationError::NameConflict { .. }
        ));
        assert!(matches!(
            map_lifecycle_registration_error(
                EventRegistrationError::InvalidCapacity
            ),
            RegistrationError::UnsupportedStorage { name, detail }
                if name == "component lifecycle event"
                    && detail == "invalid lifecycle event capacity"
        ));
    }
}
