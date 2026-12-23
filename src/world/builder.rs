//! Checked [`World`] schema construction.
//!
//! Component registration fixes each component's lifecycle policy and registers enabled
//! channels. [`WorldBuilder::build`] creates the world and allocates event storage.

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
    component_lifecycle_events: bool,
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
            component_lifecycle_events: true,
        }
    }

    /// Sets the default for component addition and removal events (enabled initially).
    ///
    /// Set this before registering components or tags to apply it to the whole world.
    /// Changing the default affects subsequent registrations only. An explicit
    /// [`ComponentOptions::with_lifecycle_events`] takes precedence. Registering the
    /// same component again with a different effective policy returns a conflict.
    ///
    /// Disabled components allocate neither channel. Their query membership and
    /// change ticks still update, and events registered with [`Self::add_event`]
    /// keep their own retention policy.
    pub fn component_lifecycle_events(&mut self, enabled: bool) -> &mut Self {
        self.component_lifecycle_events = enabled;
        self
    }

    /// Register typed component `T` with its storage and lifecycle event policy.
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
        self.finish_component(id, factory, options)
    }

    /// Register an untyped tag using the current lifecycle event default.
    pub fn register_tag(&mut self, name: &str) -> Result<ComponentId, RegistrationError> {
        self.register_tag_with_options(name, ComponentOptions::tag())
    }

    /// Register an untyped tag with an optional lifecycle override.
    /// Only [`ComponentOptions::tag`] is valid for untyped registration.
    pub fn register_tag_with_options(
        &mut self,
        name: &str,
        options: ComponentOptions,
    ) -> Result<ComponentId, RegistrationError> {
        let id = self.registry.register_untyped(&self.owner, name, options)?;
        self.finish_component(id, ComponentFactory::Sparse(SparseStore::new_tag), options)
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

    /// Builds a [`World`] with fixed component and resource slots.
    /// All registrations finish before any seed runs, so seeding and runtime
    /// access resolve each type to the same slot.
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
        let resources = resources.seal();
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
        options: ComponentOptions,
    ) -> Result<ComponentId, RegistrationError> {
        let index = id.index();
        let enabled = options
            .lifecycle_events
            .unwrap_or(self.component_lifecycle_events);
        if index < self.sparse_factories.len().max(self.table_factories.len()) {
            // A repeat must not rewire channels or invalidate previously issued event IDs.
            if self
                .lifecycle_registry
                .added_event_id(&self.owner, index)
                .is_some()
                != enabled
            {
                return Err(RegistrationError::LayoutConflict {
                    name: self.registry.component_name(&id),
                    detail: alloc::string::String::from(
                        "conflicting component lifecycle event policy",
                    ),
                });
            }
            return Ok(id);
        }
        match factory {
            ComponentFactory::Sparse(make) => {
                Self::set_factory(&mut self.sparse_factories, index, make)
            }
            ComponentFactory::Table(make) => {
                Self::set_factory(&mut self.table_factories, index, make)
            }
        }
        if enabled {
            self.lifecycle_registry
                .register_component(&mut self.event_registry, &self.owner, index)
                .map_err(map_lifecycle_registration_error)?;
        }
        Ok(id)
    }

    fn set_factory<F: Copy>(slots: &mut Vec<Option<F>>, index: usize, factory: F) {
        // Intervening indices belong to the other storage kind.
        slots.resize(index, None);
        slots.push(Some(factory));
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
