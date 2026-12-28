//! ECS [`World`]: entities, components, resources, events, and deferred [`Commands`].
//!
//! Build schema with [`WorldBuilder`], mutate immediately or through [`World::commands`]
//! followed by [`World::flush`], and resolve query plans against archetype and sparse
//! storage. Structural entity changes require an idle run guard; component value writes
//! issue [`ChangeTick`] until exhaustion poisons further mutation.

mod access;
mod builder;
mod bundle;
mod error;
mod events;
mod flush;
pub(crate) mod guard;
mod lease;
mod owner;

pub(crate) use owner::WorldOwner;
pub(crate) mod query;
mod reader;
mod resources;
mod spawn;

pub use crate::command::Commands;
pub use access::{DenseEntityScratch, EntityScratchError};
pub use builder::WorldBuilder;
pub use bundle::{Bundle, BundleWriter, DynamicBundle};
pub use error::{EventReadError, FlushError, FlushReport, WorldAllocatorError, WorldError};
pub use reader::ComponentReader;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::rc::{Rc, Weak};
use alloc::string::String;
use alloc::vec::Vec;
use core::any::{type_name, Any, TypeId};
use core::cell::{Cell, RefCell};

use crate::command::{Batch, CommandOp, CommandQueue, ErasedComponentValue};
use crate::component::{type_bits, ComponentEntry, ComponentId, ComponentKind, ComponentRegistry};
use crate::entity::{AllocatorError, EntityAllocator, EntityId};
use crate::event::{ComponentLifecycleRegistry, EventRegistry, EventStorage};
use crate::resource::ResourceStore;
use crate::storage::{ArchetypeStorage, ErasedSparseStorage, SparseStore, TypedSparseStorage};
use crate::time::{ChangeTick, ChangeTickError, WorldTick};

use self::guard::RunGuard;

pub(crate) struct WorldEvents {
    pub registry: EventRegistry,
    pub storage: EventStorage,
    pub lifecycle: ComponentLifecycleRegistry,
}

/// Minimum number of logged changes between cursor scans when the log drains completely.
const QUERY_DELTA_PRUNE_MIN: usize = 64;

/// A structural change invalidates membership for a slot. Readers resolve its current
/// generation at catch-up because the slot may have been reused.
#[derive(Clone, Copy)]
struct QueryDeltaChange {
    slot: u32,
    component_index: u32,
}

/// Live ECS world owning entities, component storage, resources, events, and commands.
pub struct World {
    owner: WorldOwner,
    allocator: EntityAllocator,
    registry: ComponentRegistry,
    sparse_stores: Vec<SparseStore>,
    archetypes: ArchetypeStorage,
    resources: ResourceStore,
    events: WorldEvents,
    command_queue: CommandQueue,
    change_tick: ChangeTick,
    world_tick: WorldTick,
    run_guard: RunGuard,
    mutation_poisoned: bool,
    lifecycle_events_suppressed: bool,
    execution_lease: Option<Weak<()>>,
    fixed_step: Option<crate::time::FixedStep>,
    query_topology_revision: u64,
    query_entity_revision: u64,
    query_component_revisions: Vec<u64>,
    /// Latest insertion tick per component, including rows since removed.
    last_added_ticks: Vec<ChangeTick>,
    query_delta_changes: VecDeque<QueryDeltaChange>,
    query_delta_prune_at: usize,
    query_delta_next_sequence: u64,
    query_delta_cursors: Vec<Weak<Cell<u64>>>,
    membership_caches: Vec<crate::world::query::cache::MembershipCacheSlot>,
    result_caches: Vec<crate::world::query::result_cache::ResultCacheSlot>,
    /// Per component: number of archetypes scanned and indices of matching archetypes.
    table_archetype_cache: Vec<(usize, Vec<usize>)>,
    query_resolve_scratch: RefCell<crate::world::query::plan_cache::QueryResolveScratch>,
    resolved_plan_cache: BTreeMap<u64, Rc<crate::world::query::plan::ResolvedPlan>>,
    /// Exact-ID plans in insertion order, oldest first.
    exact_plans: VecDeque<Rc<crate::world::query::plan::ResolvedPlan>>,
    /// Direct tuple writes cache their destination archetype by bundle type.
    bundle_archetypes: Vec<(TypeId, Option<u32>)>,
    /// Deferred spawn paths indexed by bundle hash.
    spawn_paths: Vec<SpawnPath>,
}

/// Destination columns for a contiguous sequence of inserts on a newly spawned entity.
struct SpawnPath {
    /// Lookup hint only. Reuse requires an exact match on the ordered component indices.
    bundle: u32,
    /// Components and their columns, or [`NO_COLUMN`] for sparse components and tags.
    inserts: Vec<(u32, u32)>,
    archetype: Option<u32>,
}

const NO_COLUMN: u32 = u32::MAX;

/// The longest tuple that implements [`Bundle`].
const MAX_TUPLE_BUNDLE: usize = 16;

/// The storage kind and registry index of a component.
enum ComponentPlace {
    Tag(usize),
    Table(usize),
    Sparse(usize),
}

impl ComponentPlace {
    #[inline]
    fn of(index: usize, entry: &ComponentEntry) -> Self {
        match entry.kind() {
            ComponentKind::Tag => Self::Tag(index),
            ComponentKind::Table => Self::Table(index),
            ComponentKind::Sparse => Self::Sparse(index),
        }
    }
}

// Error construction stays out of the typed accessors, which exist once per component.
#[cold]
#[inline(never)]
fn unregistered(name: &str) -> WorldError {
    WorldError::UnregisteredComponent {
        name: String::from(name),
    }
}

#[cold]
#[inline(never)]
fn wrong_storage(name: &str) -> WorldError {
    WorldError::WrongStorageKind {
        name: String::from(name),
    }
}

impl World {
    pub(crate) fn from_parts(
        owner: WorldOwner,
        registry: ComponentRegistry,
        sparse_stores: Vec<SparseStore>,
        archetypes: ArchetypeStorage,
        resources: ResourceStore,
        events: WorldEvents,
    ) -> Self {
        let component_count = registry.len();
        let command_components = (0..registry.len())
            .map(|index| {
                (
                    registry.type_id_for_index(index),
                    registry.entry_is_tag(index),
                )
            })
            .collect();
        let owner_token = owner.token();
        Self {
            command_queue: CommandQueue::configured(
                owner.clone(),
                command_components,
                registry.directory().clone(),
            ),
            owner,
            allocator: EntityAllocator::with_owner(owner_token, component_count),
            registry,
            sparse_stores,
            archetypes,
            resources,
            events,
            change_tick: ChangeTick::ZERO,
            world_tick: WorldTick::ZERO,
            run_guard: RunGuard::Idle,
            mutation_poisoned: false,
            lifecycle_events_suppressed: false,
            execution_lease: None,
            fixed_step: None,
            query_topology_revision: 1,
            query_entity_revision: 1,
            query_component_revisions: alloc::vec![1; component_count],
            last_added_ticks: alloc::vec![ChangeTick::ZERO; component_count],
            query_delta_changes: VecDeque::new(),
            query_delta_prune_at: QUERY_DELTA_PRUNE_MIN,
            query_delta_next_sequence: 0,
            query_delta_cursors: Vec::new(),
            membership_caches: Vec::new(),
            result_caches: Vec::new(),
            table_archetype_cache: Vec::new(),
            query_resolve_scratch: RefCell::new(
                crate::world::query::plan_cache::QueryResolveScratch::default(),
            ),
            resolved_plan_cache: BTreeMap::new(),
            exact_plans: VecDeque::new(),
            bundle_archetypes: Vec::new(),
            spawn_paths: Vec::new(),
        }
    }

    pub(crate) fn bump_query_topology(&mut self) {
        self.query_topology_revision = self.query_topology_revision.wrapping_add(1);
        self.query_entity_revision = self.query_entity_revision.wrapping_add(1);
    }

    pub(crate) fn bump_component_query_topology(&mut self, component_index: usize) {
        self.query_topology_revision = self.query_topology_revision.wrapping_add(1);
        if let Some(revision) = self.query_component_revisions.get_mut(component_index) {
            *revision = revision.wrapping_add(1);
        }
    }

    /// An added-only query can skip the scan if none of its components gained rows.
    pub(crate) fn window_is_empty(
        &self,
        plan: &query::plan::ResolvedPlan,
        since: ChangeTick,
        now: ChangeTick,
    ) -> bool {
        let idle = |&index: &usize| self.last_added_ticks[index] <= since;
        plan.windowed()
            && (since >= now
                || plan.changed_indices.is_empty() && plan.added_indices.iter().all(idle))
    }

    pub(crate) fn record_component_query_topology(
        &mut self,
        entity: EntityId,
        component_index: usize,
    ) {
        self.bump_component_query_topology(component_index);
        if !self.query_delta_cursors.is_empty() {
            self.log_query_delta(entity, component_index);
        }
    }

    #[inline(never)]
    fn log_query_delta(&mut self, entity: EntityId, component_index: usize) {
        if self.query_delta_changes.len() >= self.query_delta_prune_at {
            self.prune_query_delta_changes();
            if self.query_delta_cursors.is_empty() {
                return;
            }
        }
        self.rebase_query_delta_sequences_if_exhausted();
        self.push_query_delta_change(entity, component_index);
        self.query_delta_next_sequence += 1;
    }

    fn push_query_delta_change(&mut self, entity: EntityId, component_index: usize) {
        debug_assert!(self.owns_entity(entity));
        self.query_delta_changes.push_back(QueryDeltaChange {
            slot: entity.slot(),
            // Table signatures and command IDs use u32. A built world's sparse
            // indices also fit: build indexes the factory vector, which is grown
            // only through a ComponentId (u32). This is not a registry length cap.
            component_index: u32::try_from(component_index).expect("populated component index"),
        });
    }

    fn query_delta_retained_start(&self) -> u64 {
        // Every successful append advances the edge once. Only a prefix is pruned.
        self.query_delta_next_sequence - self.query_delta_changes.len() as u64
    }

    fn query_delta_offset(&self, sequence: u64) -> usize {
        sequence
            .min(self.query_delta_next_sequence)
            .saturating_sub(self.query_delta_retained_start()) as usize
    }

    fn rebase_query_delta_sequences_if_exhausted(&mut self) {
        if self.query_delta_next_sequence != u64::MAX {
            return;
        }

        let retained_start = self.query_delta_retained_start();
        assert!(
            retained_start != 0,
            "query delta sequence space exhausted while the entire u64 log remains live"
        );
        for cursor in self.query_delta_cursors.iter().filter_map(Weak::upgrade) {
            cursor.set(cursor.get().saturating_sub(retained_start));
        }
        self.query_delta_next_sequence -= retained_start;
    }

    /// Keep changes from the slowest live cursor onward. Delay the next automatic
    /// scan until the log doubles in length, subject to the minimum threshold.
    pub(crate) fn prune_query_delta_changes(&mut self) {
        let mut retain_from = self.query_delta_next_sequence;
        self.query_delta_cursors.retain(|cursor| {
            if let Some(cursor) = cursor.upgrade() {
                retain_from = retain_from.min(cursor.get());
                true
            } else {
                false
            }
        });
        let consumed = self.query_delta_offset(retain_from);
        self.query_delta_changes.drain(..consumed);
        self.query_delta_prune_at = QUERY_DELTA_PRUNE_MIN.max(2 * self.query_delta_changes.len());
    }

    pub(crate) fn ensure_table_archetypes(&mut self, component_index: usize) {
        if self.table_archetype_cache.len() <= component_index {
            self.table_archetype_cache
                .resize(component_index + 1, (0, Vec::new()));
        }
        // Lists include empty tables, so only appended archetypes can change them.
        let (seen, list) = &mut self.table_archetype_cache[component_index];
        if *seen != self.archetypes.signature_count() {
            *seen = self
                .archetypes
                .extend_with_component(component_index as u32, *seen, list);
        }
    }

    /// World tick advanced once per compiled schedule pass.
    pub fn world_tick(&self) -> WorldTick {
        self.world_tick
    }

    /// Deferred [`Commands`] queue for structural entity and component changes.
    ///
    /// Unavailable during render runs. Committed by [`World::flush`].
    pub fn commands(&mut self) -> Result<Commands<'_>, WorldError> {
        if self.run_guard.operation() == Some(crate::operation::StageOperation::Render) {
            return Err(WorldError::StructuralCommandsDuringRender);
        }
        Ok(Commands::new(self))
    }

    #[allow(dead_code)]
    pub(crate) fn begin_run(
        &mut self,
        operation: crate::operation::StageOperation,
    ) -> Result<(), WorldError> {
        if !self.run_guard.is_idle() {
            return Err(WorldError::NestedRun);
        }
        self.run_guard = RunGuard::Running {
            operation,
            event_access: None,
        };
        Ok(())
    }

    pub(crate) fn begin_system_run(
        &mut self,
        operation: crate::operation::StageOperation,
        event_access: Option<Rc<guard::EventAccess>>,
    ) -> Result<(), WorldError> {
        if !self.run_guard.is_idle() {
            return Err(WorldError::NestedRun);
        }
        self.run_guard = RunGuard::Running {
            operation,
            event_access,
        };
        Ok(())
    }

    pub(crate) fn end_run(&mut self) {
        self.run_guard = RunGuard::Idle;
    }

    #[cfg(test)]
    pub(crate) fn set_run_guard_running_for_test(
        &mut self,
        operation: crate::operation::StageOperation,
    ) {
        self.run_guard = RunGuard::Running {
            operation,
            event_access: None,
        };
    }

    pub(crate) fn commit_world_tick(&mut self, next_tick: WorldTick) {
        self.world_tick = next_tick;
    }

    /// Spawns an entity and writes a [`Bundle`], rolling back on a returned write error.
    ///
    /// Successful writes publish component-added notifications after the bundle finishes.
    /// Rollback removes inserted components before freeing the slot; it is not an unwind guard
    /// for a panicking bundle or component destructor.
    pub fn spawn_bundle<B: Bundle>(&mut self, bundle: B) -> Result<EntityId, WorldError> {
        let entity = self.spawn()?;
        self.lifecycle_events_suppressed = true;
        let write_result = bundle.write(&mut BundleWriter::new(self, entity));
        self.lifecycle_events_suppressed = false;

        match write_result {
            Ok(()) => {
                self.visit_component_indices(entity, Self::notify_component_added);
                Ok(entity)
            }
            Err(error) => {
                self.lifecycle_events_suppressed = true;
                self.remove_all_components(entity);
                self.lifecycle_events_suppressed = false;
                self.allocator
                    .free(entity)
                    .map_err(|error| self.map_allocator_error(entity, error))?;
                Err(error)
            }
        }
    }

    /// Whether the world has any table signatures, including empty archetypes.
    #[inline(always)]
    pub(crate) fn has_tables(&self) -> bool {
        self.archetypes.signature_count() != 0
    }

    /// Preallocates the destination row for a known tuple when the entity has no table row.
    /// Returns whether the bundle was cached, even if placement was skipped.
    #[inline(never)]
    pub(crate) fn place_bundle(&mut self, entity: EntityId, bundle: TypeId) -> bool {
        let mut known = self.bundle_archetypes.iter();
        let Some(&(_, archetype)) = known.find(|(known, _)| *known == bundle) else {
            return false;
        };
        if let Some(archetype) = archetype {
            // A failed insert would leave a row with missing columns.
            let ticks_remain = self.change_tick.can_advance_n(MAX_TUPLE_BUNDLE);
            if ticks_remain && self.archetypes.locate(entity.slot()).is_none() {
                self.archetypes.append_entity_slot(entity, archetype);
            }
        }
        true
    }

    /// Caches a tuple's destination once all table transitions exist.
    ///
    /// Unregistered types can fail insertion and repeated types can run a destructor.
    /// Neither may interrupt initialization of a preallocated row.
    #[cold]
    #[inline(never)]
    pub(crate) fn learn_bundle(&mut self, bundle: TypeId, types: &[TypeId]) {
        let mut path = Vec::new();
        for (at, component) in types.iter().enumerate() {
            match self.registry.index_of_type(*component) {
                Some(index) if !types[..at].contains(component) => path.push(index),
                _ => return,
            }
        }
        path.retain(|&index| self.registry.entry_is_table(index));
        let mut rest = path.iter().map(|&index| index as u32);
        let archetype = self.archetypes.follow(&mut rest);
        if archetype.map_or(0, |at| self.archetypes.width(at)) == path.len() {
            self.bundle_archetypes.push((bundle, archetype));
        }
    }

    /// Whether `entity` refers to a live slot owned by this world.
    pub fn is_alive(&self, entity: EntityId) -> bool {
        self.allocator.is_alive(entity)
    }

    /// Iterates over committed live IDs in ascending slot order, without allocating.
    ///
    /// Includes entities with no components. A queued spawn is invisible until flush;
    /// a queued despawn remains visible until flush. Slot order is local to this world.
    pub fn entity_ids(&self) -> impl Iterator<Item = EntityId> + '_ {
        self.allocator.live_ids()
    }

    pub(crate) fn owns_entity(&self, entity: EntityId) -> bool {
        self.allocator.owns(entity)
    }

    /// Allocate a new live entity.
    ///
    /// Structural mutation; requires an idle run guard.
    pub fn spawn(&mut self) -> Result<EntityId, WorldError> {
        self.ensure_idle_structural()?;
        self.ensure_mutable()?;
        let entity = self.allocator.alloc();
        self.bump_query_topology();
        Ok(entity)
    }

    /// Despawn `entity`, removing all components and freeing its slot.
    ///
    /// Structural mutation; requires an idle run guard.
    /// Removal notifications and query invalidation precede component destruction. If a
    /// destructor unwinds, removal may be partial and the entity slot is not freed or recycled.
    pub fn despawn(&mut self, entity: EntityId) -> Result<(), WorldError> {
        self.ensure_idle_structural()?;
        self.ensure_mutable()?;
        self.ensure_live_access(entity)?;
        self.remove_all_components(entity);
        self.command_queue.recheck_all();
        self.allocator
            .free_live(entity)
            .map_err(|error| self.map_allocator_error(entity, error))?;
        self.bump_query_topology();
        Ok(())
    }

    /// Insert or replace component `T` on a live entity.
    ///
    /// Returns the replaced value when the component was already present.
    /// Structural mutation; requires an idle run guard.
    pub fn insert<T: 'static>(
        &mut self,
        entity: EntityId,
        value: T,
    ) -> Result<Option<T>, WorldError> {
        self.ensure_idle_structural()?;
        self.ensure_mutable()?;
        let Some(place) = self.place_of(entity, TypeId::of::<T>()) else {
            return Err(self.no_place(entity, type_name::<T>()));
        };
        let tick = self.issue_change_tick()?;
        self.insert_at(entity, place, value, tick)
    }

    /// Requires a live entity and a storage place resolved for `T` in this world.
    fn insert_at<T: 'static>(
        &mut self,
        entity: EntityId,
        place: ComponentPlace,
        value: T,
        tick: ChangeTick,
    ) -> Result<Option<T>, WorldError> {
        match place {
            ComponentPlace::Tag(index) => {
                if self.insert_tag_index(entity, index, tick) {
                    self.emit_component_added(entity, index);
                }
                Ok(None)
            }
            ComponentPlace::Table(index) => {
                let archetypes = &mut self.archetypes;
                let replaced = archetypes.insert_table(entity, index as u32, value, tick);
                if replaced.is_none() {
                    self.emit_component_added(entity, index);
                }
                Ok(replaced)
            }
            ComponentPlace::Sparse(index) => {
                let store = self.typed_sparse_store_mut::<T>(index)?;
                let replaced = store.insert_with_tick(entity, value, tick);
                if replaced.is_none() {
                    self.allocator.note_store(entity, index);
                    self.emit_component_added(entity, index);
                }
                Ok(replaced)
            }
        }
    }

    /// Add tag `tag` to `entity`.
    ///
    /// Returns `true` when the tag was newly added.
    pub fn add_tag(&mut self, entity: EntityId, tag: &ComponentId) -> Result<bool, WorldError> {
        self.ensure_idle_structural()?;
        self.ensure_mutable()?;
        let index = self.tag_index(entity, tag)?;
        let tick = self.issue_change_tick()?;
        let added = self.insert_tag_index(entity, index, tick);
        if added {
            self.emit_component_added(entity, index);
        }
        Ok(added)
    }

    /// Remove tag `tag` from `entity`.
    ///
    /// Returns `true` when the tag was present.
    pub fn remove_tag(&mut self, entity: EntityId, tag: &ComponentId) -> Result<bool, WorldError> {
        self.ensure_idle_structural()?;
        self.ensure_mutable()?;
        let index = self.tag_index(entity, tag)?;
        let removed = self.remove_tag_index(entity, index);
        if removed {
            self.emit_component_removed(entity, index);
        }
        Ok(removed)
    }

    /// Whether `entity` carries tag `tag`.
    #[inline]
    pub fn has_tag(&self, entity: EntityId, tag: &ComponentId) -> Result<bool, WorldError> {
        let index = self.tag_index(entity, tag)?;
        Ok(self.allocator.stores().contains(entity.slot(), index))
    }

    /// The component index of a tag that can be used with a live entity.
    #[inline]
    fn tag_index(&self, entity: EntityId, tag: &ComponentId) -> Result<usize, WorldError> {
        let usable = self.allocator.is_alive(entity)
            && tag.belongs_to(&self.owner)
            && self.registry.entry_is_tag(tag.index());
        if usable {
            Ok(tag.index())
        } else {
            Err(self.unusable_tag(entity, tag))
        }
    }

    #[cold]
    #[inline(never)]
    fn unusable_tag(&self, entity: EntityId, tag: &ComponentId) -> WorldError {
        if let Err(error) = self.ensure_live_access(entity) {
            return error;
        }
        match tag.validate_owner(&self.owner) {
            Err(error) => error.into(),
            Ok(()) => wrong_storage(&format!("component {}", tag.index())),
        }
    }

    /// Read `T` from one entity, checking the entity before resolving the type.
    ///
    /// A live entity returns `None` for an absent value or a registered tag.
    /// Use [`Self::has_tag`] for tag membership and [`Self::reader`] for repeated
    /// lookups of the same type.
    pub fn get<T: 'static>(&self, entity: EntityId) -> Result<Option<&T>, WorldError> {
        let type_id = TypeId::of::<T>();
        let Some(index) = self.likely_index(entity, type_bits(type_id)) else {
            return Err(self.no_place(entity, type_name::<T>()));
        };
        if let Some(store) = self.typed_sparse_store::<T>(index) {
            return Ok(store.at_slot(entity.slot()));
        }
        if let Some(value) = self.archetypes.get_table(entity, index as u32) {
            return Ok(Some(value));
        }
        match self.registry.kind_at(index, type_id) {
            Some(ComponentKind::Table | ComponentKind::Tag) => Ok(None),
            Some(ComponentKind::Sparse) => Err(wrong_storage(type_name::<T>())),
            None => Err(unregistered(type_name::<T>())),
        }
    }

    /// Returns the component index of a registered type on a live entity from its [`type_bits`].
    /// An unregistered type may get the index of another one, whose storage holds no such value.
    #[inline(never)]
    fn likely_index(&self, entity: EntityId, bits: u64) -> Option<usize> {
        if !self.allocator.is_alive(entity) {
            return None;
        }
        self.registry.likely(bits)
    }

    /// Resolve storage for a live entity and registered type. The component may be absent.
    #[inline(always)]
    fn place_of(&self, entity: EntityId, type_id: TypeId) -> Option<ComponentPlace> {
        if !self.allocator.is_alive(entity) {
            return None;
        }
        let (index, entry) = self.registry.find_type(type_id)?;
        Some(ComponentPlace::of(index, entry))
    }

    #[cold]
    #[inline(never)]
    fn no_place(&self, entity: EntityId, name: &str) -> WorldError {
        match self.ensure_live_access(entity) {
            Err(error) => error,
            Ok(()) => unregistered(name),
        }
    }

    /// Mutable access to component `T` on a live entity.
    ///
    /// Acquiring a mutable reference issues a change tick even if the caller never
    /// writes through it. An absent value returns `None` without advancing the tick.
    /// Tags have no mutable value and return [`WorldError::WrongStorageKind`].
    pub fn get_mut<T: 'static>(&mut self, entity: EntityId) -> Result<Option<&mut T>, WorldError> {
        self.ensure_mutable()?;
        let type_id = TypeId::of::<T>();
        let Some(index) = self.likely_index(entity, type_bits(type_id)) else {
            return Err(self.no_place(entity, type_name::<T>()));
        };
        let store = self.sparse_stores.get_mut(index);
        let found = match store.and_then(SparseStore::typed_mut::<T>) {
            Some(store) => store.slot_mut(entity.slot()),
            None => {
                let archetypes = &mut self.archetypes;
                let found = archetypes.table_value_and_changed_mut(entity, index as u32);
                if found.is_none() {
                    return match self.registry.kind_at(index, type_id) {
                        Some(ComponentKind::Table) => Ok(None),
                        Some(_) => Err(wrong_storage(type_name::<T>())),
                        None => Err(unregistered(type_name::<T>())),
                    };
                }
                found
            }
        };
        let Some((value, changed)) = found else {
            return Ok(None);
        };
        *changed = Self::issue_tick(&mut self.change_tick, &mut self.mutation_poisoned)?.raw();
        Ok(Some(value))
    }

    /// Remove component `T` from `entity`, returning the stored value when present.
    ///
    /// Structural mutation; requires an idle run guard.
    pub fn remove<T: 'static>(&mut self, entity: EntityId) -> Result<Option<T>, WorldError> {
        self.ensure_idle_structural()?;
        self.ensure_mutable()?;
        let Some(place) = self.place_of(entity, TypeId::of::<T>()) else {
            return Err(self.no_place(entity, type_name::<T>()));
        };
        match place {
            ComponentPlace::Tag(index) => {
                if self.remove_tag_index(entity, index) {
                    self.emit_component_removed(entity, index);
                }
                Ok(None)
            }
            ComponentPlace::Table(index) => {
                let removed = self.archetypes.remove_table(entity, index as u32);
                if removed.is_some() {
                    self.emit_component_removed(entity, index);
                }
                Ok(removed)
            }
            ComponentPlace::Sparse(index) => {
                let removed = self.typed_sparse_store_mut::<T>(index)?.remove(entity);
                self.allocator.forget_store(entity, index);
                if removed.is_some() {
                    self.emit_component_removed(entity, index);
                }
                Ok(removed)
            }
        }
    }

    /// Number of entities storing sparse data component `T`.
    /// Registered tags and table components return [`WorldError::WrongStorageKind`].
    pub fn len_sparse<T: 'static>(&self) -> Result<usize, WorldError> {
        let type_id = TypeId::of::<T>();
        self.likely_store(type_bits(type_id))
            .and_then(SparseStore::typed::<T>)
            .map(ErasedSparseStorage::len)
            .ok_or_else(|| self.no_sparse_len(type_id, type_name::<T>()))
    }

    /// Returns the sparse store of a registered type from its [`type_bits`]. An unregistered
    /// type may get the store of another one.
    #[inline(never)]
    fn likely_store(&self, bits: u64) -> Option<&SparseStore> {
        self.sparse_stores.get(self.registry.likely(bits)?)
    }

    #[cold]
    #[inline(never)]
    fn no_sparse_len(&self, type_id: TypeId, name: &str) -> WorldError {
        match self.registry.find_type(type_id) {
            Some((index, entry)) if entry.kind() == ComponentKind::Table => {
                wrong_storage(&format!("component {index}"))
            }
            Some(_) => wrong_storage(name),
            None => unregistered(name),
        }
    }

    pub(crate) fn owner(&self) -> &WorldOwner {
        &self.owner
    }

    /// Current change tick used by queries and mutation tracking.
    pub fn change_tick(&self) -> ChangeTick {
        self.change_tick
    }

    pub(crate) fn owner_token(&self) -> WorldOwner {
        self.owner.clone()
    }

    #[cfg(test)]
    pub(crate) fn registry_id_of<T: 'static>(&self) -> Option<ComponentId> {
        self.registry.id_of::<T>(&self.owner)
    }

    pub(crate) fn registry_id_of_type(&self, type_id: TypeId) -> Option<ComponentId> {
        self.registry
            .index_of_type(type_id)
            .map(|index| ComponentId::new(self.owner.clone(), index as u32))
    }

    pub(crate) fn registry_is_table(&self, component_id: &ComponentId) -> bool {
        self.registry.is_table_component(component_id)
    }

    pub(crate) fn registry_component_name(&self, component_id: &ComponentId) -> String {
        self.registry.component_name(component_id)
    }

    pub(crate) fn registry_contains(&self, component_id: &ComponentId) -> bool {
        self.registry.storage_kind(component_id).is_some()
    }

    pub(crate) fn entity_has_component(&self, entity: EntityId, index: usize) -> bool {
        if self.registry.entry_is_table(index) {
            return self.archetypes.has_component(entity, index as u32);
        }
        self.allocator.stores().contains(entity.slot(), index)
    }

    pub(crate) fn component_added_tick(
        &self,
        entity: EntityId,
        index: usize,
    ) -> Option<ChangeTick> {
        if self.registry.entry_is_table(index) {
            return self.archetypes.table_added_tick(entity, index as u32);
        }
        self.sparse_stores.get(index)?.sparse_added_tick(entity)
    }

    pub(crate) fn component_changed_tick(
        &self,
        entity: EntityId,
        index: usize,
    ) -> Option<ChangeTick> {
        if self.registry.entry_is_table(index) {
            return self.archetypes.table_changed_tick(entity, index as u32);
        }
        self.sparse_stores.get(index)?.sparse_changed_tick(entity)
    }

    pub(crate) fn sparse_store_by_index<T: 'static>(
        &self,
        index: usize,
    ) -> Result<&TypedSparseStorage<T>, crate::query::QueryError> {
        self.typed_sparse_store(index)
            .ok_or_else(|| crate::query::QueryError::WrongStorageKind {
                name: alloc::format!("component {index}"),
            })
    }

    pub(crate) fn typed_sparse_store<T: 'static>(
        &self,
        index: usize,
    ) -> Option<&TypedSparseStorage<T>> {
        self.sparse_stores.get(index)?.typed()
    }

    pub(crate) fn command_queue_mut(&mut self) -> &mut CommandQueue {
        &mut self.command_queue
    }

    pub(crate) fn commit_command_ops(&mut self, tick: ChangeTick) -> Result<usize, WorldError> {
        // An error or a panic drops the batch, which drops the remaining values in queue order.
        let mut batch = self.command_queue.take_batch();
        let count = batch.ops.len();
        let mut at = 0;
        while at < count {
            batch.commit(at, self, tick)?;
            let op = batch.ops[at];
            at += 1;
            if let CommandOp::SpawnReserved { entity, bundle } = op {
                if self.has_tables() {
                    at += self.commit_known_spawn(entity, bundle, &mut batch, at, tick)?;
                }
            }
        }
        self.command_queue.restore_batch(batch);
        Ok(count)
    }

    /// Commits a matching spawn path directly into its destination row and returns the
    /// number of inserts consumed. On a miss, the ordinary commit loop handles all inserts,
    /// even if a known prefix allowed row placement.
    #[inline(never)]
    fn commit_known_spawn(
        &mut self,
        entity: EntityId,
        bundle: u32,
        batch: &mut Batch,
        at: usize,
        tick: ChangeTick,
    ) -> Result<usize, WorldError> {
        let next = &batch.ops[at..];
        let mut inserts = next.iter().map_while(|op| op.component_added_to(entity));
        let known = self.spawn_paths.iter().position(|at| at.bundle == bundle);
        let path = known.map(|at| &self.spawn_paths[at]);
        let path = path.filter(|path| inserts.by_ref().eq(path.inserts.iter().map(|to| to.0)));
        let Some((known, path)) = known.zip(path) else {
            if let Some(archetype) = self.follow_spawn(entity, bundle, known, next) {
                self.archetypes.append_entity_slot(entity, archetype);
            }
            return Ok(0);
        };
        let Some(archetype) = path.archetype else {
            return Ok(0);
        };
        let count = path.inserts.len();
        let row = self.archetypes.append_entity_slot(entity, archetype) as usize;
        for step in 0..count {
            let (component, column) = self.spawn_paths[known].inserts[step];
            if column == NO_COLUMN {
                batch.commit(at + step, self, tick)?;
                continue;
            }
            let (ticks, values) = self.archetypes.column_parts(archetype, column);
            ticks.stamp(row, tick);
            batch.store_first(component, values, row);
            self.emit_component_added(entity, component as usize);
        }
        Ok(count)
    }

    /// Returns the archetype reached by the known prefix. Only complete paths are cached.
    ///
    /// Stops before a repeated component. Replacing its value can run a destructor, which must
    /// find every row complete.
    #[inline(never)]
    fn follow_spawn(
        &mut self,
        entity: EntityId,
        bundle: u32,
        known: Option<usize>,
        next: &[CommandOp],
    ) -> Option<u32> {
        let at = known.unwrap_or_else(|| {
            self.spawn_paths.push(SpawnPath {
                bundle,
                inserts: Vec::new(),
                archetype: None,
            });
            self.spawn_paths.len() - 1
        });
        let path = &mut self.spawn_paths[at];
        path.inserts.clear();
        path.archetype = None;
        let (mut archetype, mut added) = (None, 0usize);
        for op in next {
            let Some(index) = op.component_added_to(entity) else {
                break;
            };
            // High indices share the last bit. A false duplicate only shortens the lookahead.
            let before = added;
            added |= 1 << index.min(usize::BITS - 1);
            let known = match self.registry.entry_is_table(index as usize) {
                _ if added == before => None,
                true => self.archetypes.step(archetype, index),
                false => Some(archetype),
            };
            let Some(next) = known else {
                path.inserts.clear();
                return archetype;
            };
            archetype = next;
            path.inserts.push((index, NO_COLUMN));
        }
        path.archetype = archetype;
        for (index, column) in &mut path.inserts {
            let known = archetype.and_then(|at| self.archetypes.column_of(at, *index));
            *column = known.unwrap_or(NO_COLUMN);
        }
        archetype
    }

    pub(crate) fn allocator_mut(&mut self) -> &mut EntityAllocator {
        &mut self.allocator
    }

    pub(crate) fn allocator_is_reserved(&self, entity: EntityId) -> bool {
        self.allocator.is_reserved(entity)
    }

    pub(crate) fn ensure_command_target(&self, entity: EntityId) -> Result<(), WorldError> {
        if !self.owns_entity(entity) {
            return Err(WorldError::EntityOwnerMismatch { entity });
        }
        if self.allocator.is_alive(entity) || self.allocator.is_reserved(entity) {
            Ok(())
        } else {
            Err(WorldError::StaleEntity { entity })
        }
    }

    pub(crate) fn component_index<T: 'static>(&self) -> Result<usize, WorldError> {
        self.registry
            .index_of_type(TypeId::of::<T>())
            .ok_or_else(|| unregistered(type_name::<T>()))
    }

    pub(crate) fn is_tag_component(&self, component_id: &ComponentId) -> bool {
        self.registry.is_tag(component_id) == Some(true)
    }

    pub(crate) fn validate_tag(&self, component_index: u32) -> Result<(), String> {
        let index = component_index as usize;
        if self.registry.entry_is_tag(index) {
            return Ok(());
        }
        let kind = match self.registry.type_id_for_index(index) {
            Some(_) => "WrongStorageKind",
            None => "UnregisteredComponent",
        };
        // Match WorldError's Debug detail; this generated name never needs escaping.
        Err(format!(
            r#"{kind} {{ name: "component {component_index}" }}"#
        ))
    }

    pub(crate) fn commit_reserved_spawn(
        &mut self,
        entity: EntityId,
        tick: ChangeTick,
    ) -> Result<(), WorldError> {
        let _ = tick;
        self.allocator
            .commit_reserved(entity)
            .map_err(|error| self.map_allocator_error(entity, error))?;
        self.bump_query_topology();
        Ok(())
    }

    pub(crate) fn commit_despawn(&mut self, entity: EntityId) -> Result<(), WorldError> {
        if self.allocator.is_reserved(entity) {
            return self
                .allocator
                .release_reserved(entity)
                .map_err(|error| self.map_allocator_error(entity, error));
        }
        self.remove_all_components(entity);
        self.allocator
            .free(entity)
            .map_err(|error| self.map_allocator_error(entity, error))?;
        self.bump_query_topology();
        Ok(())
    }

    /// The queue or bundle must validate the payload type before committing the row. `store` writes
    /// the value to its row and returns `true` when the row is new.
    #[inline(always)]
    pub(crate) fn commit_insert_erased(
        &mut self,
        entity: EntityId,
        component_index: u32,
        tick: ChangeTick,
        store: impl FnOnce(&mut dyn Any, usize) -> bool,
    ) {
        let index = component_index as usize;
        let new = match self.registry.entry(index).kind() {
            ComponentKind::Tag => self.insert_tag_index(entity, index, tick),
            ComponentKind::Table => {
                let (values, row) = self.archetypes.admit(entity, component_index, tick);
                store(values, row)
            }
            ComponentKind::Sparse => {
                let sparse = self.sparse_stores[index].as_erased_mut();
                let (rows, values) = sparse.expect("a sparse component has a store").parts();
                let new = store(values, rows.admit(entity.slot(), tick));
                if new {
                    self.allocator.note_store(entity, index);
                }
                new
            }
        };
        if new {
            self.emit_component_added(entity, index);
        }
    }

    pub(crate) fn commit_insert_tag_index(
        &mut self,
        entity: EntityId,
        component_index: u32,
        tick: ChangeTick,
    ) -> Result<(), WorldError> {
        if self.insert_tag_index(entity, component_index as usize, tick) {
            self.emit_component_added(entity, component_index as usize);
        }
        Ok(())
    }

    pub(crate) fn commit_remove_index(
        &mut self,
        entity: EntityId,
        component_index: u32,
        tick: ChangeTick,
    ) -> Result<(), WorldError> {
        let _ = tick;
        let index = component_index as usize;
        if !self.entity_has_component(entity, index) {
            return Ok(());
        }
        // Dropping the value can unwind, so queries and readers learn of the removal first, as
        // they do when an entity despawns.
        self.emit_component_removed(entity, index);
        if self.registry.entry_is_table(index) {
            self.archetypes.remove_table_index(entity, component_index);
        } else {
            self.allocator.forget_store(entity, index);
            self.sparse_stores[index].remove_entity(entity);
        }
        Ok(())
    }

    pub(crate) fn insert_dynamic(
        &mut self,
        entity: EntityId,
        component_id: ComponentId,
        value: Box<dyn ErasedComponentValue>,
    ) -> Result<Option<()>, WorldError> {
        let tick = self.issue_change_tick()?;
        let index = component_id.index() as u32;
        self.commit_insert_erased(entity, index, tick, |values, row| value.store(values, row));
        Ok(None)
    }

    pub(crate) fn add_tag_id(
        &mut self,
        entity: EntityId,
        tag: ComponentId,
    ) -> Result<(), WorldError> {
        let tick = self.issue_change_tick()?;
        self.commit_insert_tag_index(entity, tag.index() as u32, tick)
    }

    pub(crate) fn ensure_mutable(&self) -> Result<(), WorldError> {
        if self.mutation_poisoned {
            Err(WorldError::ChangeTickExhausted)
        } else {
            Ok(())
        }
    }

    fn component_id<T: 'static>(&self) -> Result<ComponentId, WorldError> {
        self.registry
            .id_of::<T>(&self.owner)
            .ok_or_else(|| unregistered(type_name::<T>()))
    }

    fn typed_sparse_store_mut<T: 'static>(
        &mut self,
        index: usize,
    ) -> Result<&mut TypedSparseStorage<T>, WorldError> {
        self.sparse_stores
            .get_mut(index)
            .and_then(|store| store.typed_mut::<T>())
            .ok_or_else(|| wrong_storage(type_name::<T>()))
    }

    fn tag_store_mut(&mut self, index: usize) -> &mut crate::storage::TagSparseStorage {
        self.sparse_stores
            .get_mut(index)
            .and_then(|store| store.tag_mut())
            .expect("tag store exists for tag component")
    }

    fn insert_tag_index(&mut self, entity: EntityId, index: usize, tick: ChangeTick) -> bool {
        self.allocator.note_store(entity, index);
        self.tag_store_mut(index).insert_with_tick(entity, tick)
    }

    fn remove_tag_index(&mut self, entity: EntityId, index: usize) -> bool {
        self.allocator.forget_store(entity, index);
        self.tag_store_mut(index).remove(entity)
    }

    /// Removes storage rows before the caller frees the entity's allocator slot.
    /// Unless suppressed for bundle rollback, notifications precede all drops. A sparse
    /// destructor panic stops subsequent stores, whereas archetype removal finishes its
    /// remaining columns with a drop guard.
    fn remove_all_components(&mut self, entity: EntityId) {
        if !self.lifecycle_events_suppressed {
            self.visit_component_indices(entity, Self::notify_component_removed);
        }
        for word in 0..self.allocator.stores().words() {
            for index in self.allocator.stores().indices(entity.slot(), word) {
                self.allocator.forget_store(entity, index);
                self.sparse_stores[index].remove_entity(entity);
            }
        }
        debug_assert!(!self
            .sparse_stores
            .iter()
            .any(|store| store.contains_entity(entity)));
        self.archetypes.remove_entity(entity);
    }

    // Lifecycle emission updates event channels and query revisions, never membership.
    fn visit_component_indices(
        &mut self,
        entity: EntityId,
        mut emit: impl FnMut(&mut Self, EntityId, usize),
    ) {
        for word in 0..self.allocator.stores().words() {
            for index in self.allocator.stores().indices(entity.slot(), word) {
                emit(self, entity, index);
            }
        }
        if let Some((archetype, _)) = self.archetypes.locate(entity.slot()) {
            let mut column = 0;
            while let Some(index) = self.archetypes.component_at(archetype, column) {
                emit(self, entity, index as usize);
                column += 1;
            }
        }
    }

    #[inline]
    fn ensure_live_access(&self, entity: EntityId) -> Result<(), WorldError> {
        if self.allocator.is_alive(entity) {
            Ok(())
        } else {
            Err(self.not_live(entity))
        }
    }

    #[cold]
    #[inline(never)]
    fn not_live(&self, entity: EntityId) -> WorldError {
        if !self.owns_entity(entity) {
            WorldError::EntityOwnerMismatch { entity }
        } else if self.allocator.is_reserved(entity) {
            WorldError::EntityNotLive { entity }
        } else {
            WorldError::StaleEntity { entity }
        }
    }

    fn ensure_idle_structural(&self) -> Result<(), WorldError> {
        if self.run_guard.is_idle() {
            Ok(())
        } else {
            Err(WorldError::StructuralMutationDuringRun)
        }
    }

    fn issue_change_tick(&mut self) -> Result<ChangeTick, WorldError> {
        Self::issue_tick(&mut self.change_tick, &mut self.mutation_poisoned)
    }

    fn issue_tick(
        change_tick: &mut ChangeTick,
        poisoned: &mut bool,
    ) -> Result<ChangeTick, WorldError> {
        match change_tick.issue() {
            Ok(tick) => Ok(tick),
            Err(ChangeTickError::Exhausted) => {
                *poisoned = true;
                Err(WorldError::ChangeTickExhausted)
            }
        }
    }

    fn map_allocator_error(&self, entity: EntityId, error: AllocatorError) -> WorldError {
        match error {
            AllocatorError::GenerationOverflow => {
                WorldError::Allocator(WorldAllocatorError::GenerationOverflow)
            }
            AllocatorError::SlotRetired => WorldError::Allocator(WorldAllocatorError::SlotRetired),
            AllocatorError::StaleEntity | AllocatorError::DoubleFree | AllocatorError::NotLive => {
                WorldError::StaleEntity { entity }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_change_tick_for_test(&mut self, tick: ChangeTick) {
        set_change_tick_for_test(self, tick);
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn set_world_tick_for_test(&mut self, raw: u64) {
        set_world_tick_for_test(self, raw);
    }
}

#[cfg(test)]
pub(crate) fn set_change_tick_for_test(world: &mut World, tick: ChangeTick) {
    world.change_tick = tick;
}

#[cfg(test)]
pub(crate) fn set_world_tick_for_test(world: &mut World, raw: u64) {
    world.world_tick.set_raw(raw);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::entity::AllocatorError;
    use crate::time::ChangeTick;

    #[derive(Clone, Copy)]
    struct Marker(u8);

    #[derive(Clone, Copy)]
    struct Other(#[allow(dead_code)] u8);

    #[derive(Clone, Copy)]
    struct TableComp(i32);

    #[derive(Clone, Copy)]
    struct Player;

    fn test_world() -> World {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("register marker");
        builder
            .register_component::<Other>(ComponentOptions::sparse())
            .expect("register other");
        builder.build().expect("build")
    }

    fn table_world() -> World {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("register marker");
        builder
            .register_component::<TableComp>(ComponentOptions::table())
            .expect("register table");
        builder.build().expect("build")
    }

    #[test]
    fn table_insert_round_trip() {
        let mut world = table_world();
        let entity = world.spawn().expect("spawn");
        assert!(world
            .insert(entity, TableComp(7))
            .expect("insert")
            .is_none());
        assert_eq!(
            world.get::<TableComp>(entity).expect("get").map(|c| c.0),
            Some(7)
        );
    }

    #[test]
    fn tag_insert_and_has() {
        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Player>(ComponentOptions::tag())
            .expect("register");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        assert!(world.add_tag(entity, &tag).expect("add"));
        assert!(world.has_tag(entity, &tag).expect("has"));
    }

    #[test]
    fn structural_mutation_rejects_while_running() {
        let mut world = test_world();
        let entity = world.spawn().expect("spawn before run");
        world
            .begin_run(crate::operation::StageOperation::Update)
            .expect("begin");
        assert!(matches!(
            world.insert(entity, Marker(1)),
            Err(WorldError::StructuralMutationDuringRun)
        ));
        world.end_run();
    }

    #[test]
    fn resource_scope_tick_exhaustion_restores_resource_without_scope_sentinel() {
        #[derive(Debug, PartialEq)]
        struct Score(i32);

        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        let mut world = builder.build().expect("build");
        world.insert_resource(Score(1)).expect("seed");
        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX - 1));
        world.insert_resource(Score(2)).expect("consume last tick");

        let result = world.resource_scope_mut::<Score, _>(|_, _| ());
        assert!(matches!(result, Err(WorldError::ChangeTickExhausted)));
        assert_eq!(
            world.resource::<Score>().expect("unchanged"),
            Some(&Score(2))
        );
    }

    #[test]
    fn resource_scope_closure_mutates_before_restore() {
        #[derive(Debug, PartialEq)]
        struct Score(i32);

        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        let mut world = builder.build().expect("build");
        world.insert_resource(Score(1)).expect("seed");

        world
            .resource_scope_mut::<Score, _>(|value, _| {
                value.expect("score is present").0 = 5;
            })
            .expect("scope");

        assert_eq!(world.resource::<Score>().expect("get"), Some(&Score(5)));
    }

    #[test]
    fn resource_scope_ref_preserves_ticks_and_mut_scope_marks_present_only() {
        #[derive(Debug, PartialEq)]
        struct Score(i32);
        #[derive(Debug, PartialEq)]
        struct Other(i32);

        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        builder.register_resource::<Other>();
        let mut world = builder.build().expect("build");
        world.insert_resource(Score(1)).expect("seed");

        world
            .resource_scope_ref::<Score, _>(|value, _| {
                assert_eq!(value, Some(&Score(1)));
            })
            .expect("ref scope");
        assert_eq!(
            world.resource_changed_tick::<Score>().expect("tick"),
            Some(ChangeTick::from_raw(1))
        );

        world
            .resource_scope_mut::<Other, _>(|value, _| assert!(value.is_none()))
            .expect("missing mut scope");
        world.insert_resource(Other(2)).expect("insert other");
        assert_eq!(
            world.resource_changed_tick::<Other>().expect("tick"),
            Some(ChangeTick::from_raw(2))
        );

        world
            .resource_scope_mut::<Score, _>(|value, _| value.expect("score").0 = 3)
            .expect("mut scope");
        assert_eq!(
            world.resource_changed_tick::<Score>().expect("tick"),
            Some(ChangeTick::from_raw(3))
        );
    }

    #[test]
    #[cfg(feature = "std")]
    fn resource_scope_ref_restores_exact_ticks_after_unwind() {
        #[derive(Debug, PartialEq)]
        struct Score(i32);

        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        let mut world = builder.build().expect("build");
        world.insert_resource(Score(1)).expect("seed");

        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = world.resource_scope_ref::<Score, _>(|value, _| {
                assert_eq!(value, Some(&Score(1)));
                panic!("scope panic");
            });
        }));
        assert!(panic.is_err());
        assert_eq!(
            world.resource_added_tick::<Score>().expect("added"),
            Some(ChangeTick::from_raw(1))
        );
        assert_eq!(
            world.resource_changed_tick::<Score>().expect("changed"),
            Some(ChangeTick::from_raw(1))
        );
    }

    #[test]
    fn frame_events_clear_per_operation() {
        use crate::event::{EventOptions, EventReaderStart};
        use crate::operation::StageOperation;

        #[derive(Clone, Copy)]
        struct FrameEvent(#[allow(dead_code)] u8);

        let mut builder = WorldBuilder::new();
        builder
            .add_event::<FrameEvent>(EventOptions::frame(StageOperation::Update))
            .expect("register");
        let mut world = builder.build().expect("build");
        world.send(FrameEvent(1)).expect("send");
        world.clear_frame_events(StageOperation::Update);
        let mut reader = world
            .event_reader::<FrameEvent>(EventReaderStart::OldestRetained)
            .expect("reader");
        assert!(world.read_event(&mut reader).expect("read").is_none());
    }

    #[test]
    fn render_rejects_structural_commands() {
        let mut world = test_world();
        world
            .begin_run(crate::operation::StageOperation::Render)
            .expect("begin");
        assert!(matches!(
            world.commands(),
            Err(WorldError::StructuralCommandsDuringRender)
        ));
        world.end_run();
    }

    #[test]
    fn nested_run_rejected() {
        let mut world = test_world();
        world
            .begin_run(crate::operation::StageOperation::Update)
            .expect("begin");
        assert!(matches!(
            world.begin_run(crate::operation::StageOperation::Render),
            Err(WorldError::NestedRun)
        ));
        world.end_run();
    }

    #[test]
    fn missing_component_lookup_does_not_issue_change_tick() {
        let mut world = test_world();
        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX - 2));
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Marker(1)).expect("seed");
        assert!(world.get_mut::<Other>(entity).expect("missing").is_none());
        assert!(world
            .insert(entity, Marker(2))
            .expect("still mutable")
            .is_some());
        assert!(matches!(
            world.insert(entity, Marker(3)),
            Err(WorldError::ChangeTickExhausted)
        ));
    }

    #[test]
    fn get_mut_stamps_only_successful_access_for_both_storage_kinds() {
        for options in [ComponentOptions::table(), ComponentOptions::sparse()] {
            let mut builder = WorldBuilder::new();
            let index = builder
                .register_component::<i32>(options)
                .expect("register")
                .index();
            let mut world = builder.build().expect("build");
            let hit = world.spawn().expect("spawn");
            let miss = world.spawn().expect("spawn");
            world.insert(hit, 42_i32).expect("insert");
            let added = world.change_tick();
            assert_eq!(
                world.get_mut::<i32>(hit).expect("lookup").as_deref(),
                Some(&42)
            );
            let stamp = ChangeTick::from_raw(added.raw() + 1);
            assert_eq!(world.change_tick(), stamp);
            assert_eq!(world.component_changed_tick(hit, index), Some(stamp));
            assert_eq!(world.component_added_tick(hit, index), Some(added));

            let max = ChangeTick::from_raw(u64::MAX);
            world.set_change_tick_for_test(max);
            assert!(world.get_mut::<i32>(miss).expect("absent").is_none());
            assert_eq!(world.change_tick(), max);
            assert!(!world.is_mutation_poisoned());
            assert_eq!(
                world.get_mut::<i32>(hit),
                Err(WorldError::ChangeTickExhausted)
            );
            assert!(world.is_mutation_poisoned());
            assert_eq!(world.change_tick(), max);
            assert_eq!(world.get::<i32>(hit).expect("read"), Some(&42));
            assert_eq!(world.component_changed_tick(hit, index), Some(stamp));
            assert_eq!(world.component_added_tick(hit, index), Some(added));
            assert_eq!(
                world.get_mut::<i32>(miss),
                Err(WorldError::ChangeTickExhausted)
            );
            assert_eq!(
                world.get_mut::<u8>(hit),
                Err(WorldError::ChangeTickExhausted)
            );
        }
    }

    #[test]
    fn component_ticks_track_sparse_table_and_tag() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("sparse");
        builder
            .register_component::<TableComp>(ComponentOptions::table())
            .expect("table");
        let tag = builder
            .register_component::<Player>(ComponentOptions::tag())
            .expect("tag");
        let mut world = builder.build().expect("build");

        let sparse_entity = world.spawn().expect("sparse");
        world
            .insert(sparse_entity, Marker(1))
            .expect("sparse insert");
        let sparse_index = world.registry_id_of::<Marker>().expect("id").index();
        let sparse_added = world
            .component_added_tick(sparse_entity, sparse_index)
            .expect("sparse added");
        world
            .get_mut::<Marker>(sparse_entity)
            .expect("mut")
            .expect("present")
            .0 = 2;
        let sparse_changed = world
            .component_changed_tick(sparse_entity, sparse_index)
            .expect("sparse changed");
        assert!(sparse_changed > sparse_added);

        let table_entity = world.spawn().expect("table");
        world
            .insert(table_entity, TableComp(3))
            .expect("table insert");
        let table_index = world.registry_id_of::<TableComp>().expect("id").index();
        assert!(world
            .component_added_tick(table_entity, table_index)
            .is_some());
        world
            .get_mut::<TableComp>(table_entity)
            .expect("mut")
            .expect("present")
            .0 = 4;
        assert!(world
            .component_changed_tick(table_entity, table_index)
            .is_some());

        let tag_entity = world.spawn().expect("tag");
        world.add_tag(tag_entity, &tag).expect("add tag");
        let tag_index = tag.index();
        assert!(world.component_added_tick(tag_entity, tag_index).is_some());
    }

    #[test]
    fn change_tick_exhaustion_poison_world_mutations() {
        let mut world = test_world();
        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX - 1));
        let entity = world.spawn().expect("spawn before exhaustion");
        world.insert(entity, Marker(1)).expect("consume last tick");
        assert!(matches!(
            world.insert(entity, Marker(2)),
            Err(WorldError::ChangeTickExhausted)
        ));
        assert_eq!(world.spawn(), Err(WorldError::ChangeTickExhausted));
        assert!(world.is_alive(entity));
        assert_eq!(
            world
                .get::<Marker>(entity)
                .expect("read-only get")
                .map(|m| m.0),
            Some(1)
        );

        assert!(matches!(
            world.commands().expect("commands").despawn(entity),
            Err(WorldError::ChangeTickExhausted)
        ));
        assert!(!world.has_pending_commands());
    }

    #[test]
    fn get_mut_table_absent_returns_none() {
        let mut world = table_world();
        let entity = world.spawn().expect("spawn");
        assert!(world.get_mut::<TableComp>(entity).expect("mut").is_none());
    }

    #[test]
    fn remove_tag_via_remove_generic_emits_removed() {
        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Player>(ComponentOptions::tag())
            .expect("tag");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.add_tag(entity, &tag).expect("add");
        assert!(world.remove::<Player>(entity).expect("remove").is_none());
        assert!(!world.has_tag(entity, &tag).expect("has"));
    }

    #[test]
    fn len_sparse_reports_members() {
        let mut world = test_world();
        let a = world.spawn().expect("a");
        let b = world.spawn().expect("b");
        world.insert(a, Marker(1)).expect("a");
        world.insert(b, Marker(2)).expect("b");
        assert_eq!(world.len_sparse::<Marker>().expect("len"), 2);
    }

    #[test]
    fn ensure_command_target_rejects_stale_entity() {
        let mut world = test_world();
        let entity = world.spawn().expect("spawn");
        world.despawn(entity).expect("despawn");
        assert!(matches!(
            world.ensure_command_target(entity),
            Err(WorldError::StaleEntity { .. })
        ));
    }

    #[test]
    fn generation_overflow_on_despawn_maps_allocator_error() {
        let mut world = test_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Marker(1)).expect("insert");
        world
            .allocator_mut()
            .set_generation_for_test(entity, u32::MAX);
        let exhausted = entity.with_generation(u32::MAX);
        assert!(matches!(
            world.despawn(exhausted),
            Err(WorldError::Allocator(
                WorldAllocatorError::GenerationOverflow
            ))
        ));
    }

    #[test]
    fn commit_reserved_spawn_maps_slot_retired() {
        let mut world = test_world();
        let entity = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        world
            .allocator_mut()
            .set_generation_for_test(entity, u32::MAX);
        let exhausted = entity.with_generation(u32::MAX);
        assert_eq!(
            world.allocator_mut().release_reserved(exhausted),
            Err(AllocatorError::GenerationOverflow)
        );
        assert!(matches!(
            world.commit_reserved_spawn(exhausted, ChangeTick::from_raw(1)),
            Err(WorldError::Allocator(WorldAllocatorError::SlotRetired))
        ));
    }

    #[test]
    fn commit_despawn_releases_reserved_spawn() {
        let mut world = test_world();
        let reserved = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        world
            .commands()
            .expect("commands")
            .despawn(reserved)
            .expect("queue");
        world.flush().expect("flush");
        assert!(!world.is_alive(reserved));
    }

    #[test]
    fn deferred_commit_paths_cover_table_sparse_and_tag() {
        use crate::world::DynamicBundle;

        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Player>(ComponentOptions::tag())
            .expect("tag");
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("sparse");
        builder
            .register_component::<TableComp>(ComponentOptions::table())
            .expect("table");
        let mut world = builder.build().expect("build");

        let mut bundle = DynamicBundle::new();
        bundle.push_tag(&tag).expect("tag");
        bundle.push(&world, Marker(3)).expect("sparse");
        bundle.push(&world, TableComp(8)).expect("table");
        let entity = world
            .commands()
            .expect("commands")
            .spawn_bundle(bundle)
            .expect("spawn");
        world.flush().expect("flush");

        assert!(world.has_tag(entity, &tag).expect("tag"));
        assert_eq!(
            world.get::<Marker>(entity).expect("sparse").map(|m| m.0),
            Some(3)
        );
        assert_eq!(
            world.get::<TableComp>(entity).expect("table").map(|c| c.0),
            Some(8)
        );

        world
            .commands()
            .expect("commands")
            .remove::<Marker>(entity)
            .expect("remove sparse");
        world.flush().expect("flush sparse remove");
        assert!(world.remove_tag(entity, &tag).expect("remove tag"));
        assert!(!world.has_tag(entity, &tag).expect("tag gone"));
        assert!(world.get::<Marker>(entity).expect("sparse gone").is_none());
    }

    #[test]
    fn remove_tag_via_remove_tag_emits_removed() {
        use crate::event::EventReaderStart;

        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Player>(ComponentOptions::tag())
            .expect("tag");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.add_tag(entity, &tag).expect("add");
        let mut reader = world
            .on_remove_reader::<Player>(EventReaderStart::OldestRetained)
            .expect("reader");
        assert!(world.remove_tag(entity, &tag).expect("remove"));
        assert!(!world.has_tag(entity, &tag).expect("gone"));
        assert!(world.read_event(&mut reader).expect("read").is_some());
    }

    #[test]
    fn sparse_remove_emits_component_removed() {
        use crate::event::EventReaderStart;

        let mut world = test_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Marker(1)).expect("insert");
        let mut reader = world
            .on_remove_reader::<Marker>(EventReaderStart::OldestRetained)
            .expect("reader");
        assert_eq!(
            world.remove::<Marker>(entity).expect("remove").map(|m| m.0),
            Some(1)
        );
        assert!(world.read_event(&mut reader).expect("read").is_some());
    }

    #[test]
    fn component_changed_tick_for_tag_matches_added_on_insert() {
        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Player>(ComponentOptions::tag())
            .expect("tag");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.add_tag(entity, &tag).expect("add");
        let tag_index = tag.index();
        let added = world
            .component_added_tick(entity, tag_index)
            .expect("tag add records added tick");
        assert_eq!(world.component_changed_tick(entity, tag_index), Some(added));

        assert!(!world.add_tag(entity, &tag).expect("re-add existing tag"));
        let changed_after_readd = world
            .component_changed_tick(entity, tag_index)
            .expect("re-add bumps changed tick");
        assert!(changed_after_readd > added);
    }

    #[test]
    fn entity_has_component_checks_tag_presence() {
        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Player>(ComponentOptions::tag())
            .expect("tag");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.add_tag(entity, &tag).expect("add");
        assert!(world.entity_has_component(entity, tag.index()));
    }

    #[test]
    fn sparse_store_by_index_rejects_wrong_type() {
        let world = test_world();
        let index = world.registry_id_of::<Marker>().expect("id").index();
        assert!(matches!(
            world.sparse_store_by_index::<Other>(index),
            Err(crate::query::QueryError::WrongStorageKind { .. })
        ));
    }

    #[test]
    fn ensure_mutable_rejects_poisoned_world() {
        let mut world = test_world();
        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX - 1));
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Marker(1)).expect("consume");
        assert!(matches!(
            world.insert(entity, Marker(2)),
            Err(WorldError::ChangeTickExhausted)
        ));
        assert!(matches!(
            world.ensure_mutable(),
            Err(WorldError::ChangeTickExhausted)
        ));
    }

    #[test]
    fn get_mut_sparse_wrong_storage_kind() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<TableComp>(ComponentOptions::table())
            .expect("table");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, TableComp(1)).expect("insert");
        assert!(matches!(
            world.get_mut::<Marker>(entity),
            Err(WorldError::UnregisteredComponent { .. })
        ));
    }

    #[test]
    fn despawn_emits_table_component_removed() {
        let mut world = table_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, TableComp(1)).expect("insert");
        world.despawn(entity).expect("despawn");
        assert!(!world.is_alive(entity));
    }

    #[test]
    fn remove_generic_on_table_emits_removed() {
        use crate::event::EventReaderStart;

        let mut world = table_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, TableComp(4)).expect("insert");
        let mut reader = world
            .on_remove_reader::<TableComp>(EventReaderStart::OldestRetained)
            .expect("reader");
        assert_eq!(
            world
                .remove::<TableComp>(entity)
                .expect("remove")
                .map(|c| c.0),
            Some(4)
        );
        assert!(world.read_event(&mut reader).expect("read").is_some());
    }

    #[test]
    fn commit_remove_sparse_missing_entity_is_noop() {
        let mut world = test_world();
        let entity = world.spawn().expect("spawn");
        let index = world.registry_id_of::<Marker>().expect("id").index() as u32;
        world
            .commit_remove_index(entity, index, ChangeTick::from_raw(1))
            .expect("noop");
    }

    #[test]
    fn get_mut_tag_component_reports_wrong_storage_kind() {
        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Player>(ComponentOptions::tag())
            .expect("tag");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.add_tag(entity, &tag).expect("add");
        assert!(matches!(
            world.get_mut::<Player>(entity),
            Err(WorldError::WrongStorageKind { .. })
        ));
    }

    // Bundles and queues resolve or compare the type before a value gets here.
    #[test]
    #[should_panic(expected = "values match the registered component type")]
    fn commit_insert_erased_rejects_wrong_type() {
        let mut world = test_world();
        let entity = world.spawn().expect("spawn");
        let marker_index = world.registry_id_of::<Marker>().expect("id").index() as u32;
        let tick = ChangeTick::from_raw(1);
        world.commit_insert_erased(entity, marker_index, tick, |values, row| {
            Box::new(Other(1)).store(values, row)
        });
    }

    #[test]
    fn map_allocator_error_maps_stale_entity() {
        let mut world = test_world();
        let entity = world.spawn().expect("spawn");
        world.despawn(entity).expect("free");
        assert!(matches!(
            world.despawn(entity),
            Err(WorldError::StaleEntity { .. })
        ));
    }

    #[test]
    fn sparse_store_helpers_reject_wrong_type() {
        let mut world = test_world();
        let marker_id = world.registry_id_of::<Marker>().expect("marker");
        assert!(matches!(
            world.typed_sparse_store_mut::<TableComp>(marker_id.index()),
            Err(WorldError::WrongStorageKind { .. })
        ));
    }

    #[test]
    fn commit_remove_table_component_via_index() {
        let mut world = table_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, TableComp(3)).expect("insert");
        let index = world.registry_id_of::<TableComp>().expect("id").index() as u32;
        world
            .commit_remove_index(entity, index, ChangeTick::from_raw(1))
            .expect("remove");
        assert!(world.get::<TableComp>(entity).expect("get").is_none());
    }

    #[test]
    fn resource_added_tick_reports_insert_tick() {
        #[derive(Debug, PartialEq)]
        struct Score(i32);

        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        let mut world = builder.build().expect("build");
        world.insert_resource(Score(1)).expect("insert");
        assert!(world
            .resource_added_tick::<Score>()
            .expect("tick")
            .is_some());
    }

    #[test]
    fn corrupted_sparse_store_reports_wrong_kind_on_read_and_write() {
        use crate::storage::SparseStore;

        let mut world = test_world();
        let entity = world.spawn().expect("spawn");
        let index = world.registry_id_of::<Marker>().expect("id").index();
        for store in [SparseStore::new_tag(), SparseStore::new_typed::<[u64; 4]>()] {
            world.sparse_stores[index] = store;
            assert!(matches!(
                world.reader::<Marker>(),
                Err(WorldError::WrongStorageKind { .. })
            ));
            assert!(matches!(
                world.insert(entity, Marker(1)),
                Err(WorldError::WrongStorageKind { .. })
            ));
            assert!(matches!(
                world.get::<Marker>(entity),
                Err(WorldError::WrongStorageKind { .. })
            ));
            assert!(matches!(
                world.get_mut::<Marker>(entity),
                Err(WorldError::WrongStorageKind { .. })
            ));
            assert!(world.len_sparse::<Marker>().is_err());
        }
    }

    #[test]
    fn a_component_type_that_shares_an_index_entry_is_refused() {
        for options in [ComponentOptions::sparse(), ComponentOptions::table()] {
            let mut builder = WorldBuilder::new();
            builder
                .register_component::<Marker>(options)
                .expect("register");
            let mut world = builder.build().expect("build");
            let entity = world.spawn_bundle((Marker(1),)).expect("spawn");
            let tick = world.change_tick;

            // Index entries keep 16 bits of a type ID, so an unregistered type can match one.
            let other = TypeId::of::<Other>();
            world.registry.collide_with_first(other);
            assert_eq!(world.likely_index(entity, type_bits(other)), Some(0));
            assert!(matches!(
                world.get::<Other>(entity),
                Err(WorldError::UnregisteredComponent { .. })
            ));
            assert!(matches!(
                world.get_mut::<Other>(entity),
                Err(WorldError::UnregisteredComponent { .. })
            ));
            assert!(matches!(
                world.len_sparse::<Other>(),
                Err(WorldError::UnregisteredComponent { .. })
            ));
            assert_eq!(world.change_tick, tick);
        }
    }

    #[test]
    fn remove_generic_on_tag_emits_removed() {
        use crate::event::EventReaderStart;

        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Player>(ComponentOptions::tag())
            .expect("tag");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.add_tag(entity, &tag).expect("add");
        let mut reader = world
            .on_remove_reader::<Player>(EventReaderStart::OldestRetained)
            .expect("reader");
        assert!(world.remove::<Player>(entity).expect("remove").is_none());
        assert!(!world.has_tag(entity, &tag).expect("gone"));
        assert!(world.read_event(&mut reader).expect("read").is_some());
    }

    #[test]
    fn commit_despawn_on_reserved_entity_releases_slot() {
        let mut world = test_world();
        let reserved = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        world.commit_despawn(reserved).expect("release");
        assert!(!world.is_alive(reserved));
    }

    #[test]
    fn commit_despawn_retires_exhausted_live_and_reserved_slots() {
        let mut world = test_world();
        let live = world.spawn().unwrap();
        let reserved = world.commands().unwrap().spawn().unwrap();
        for entity in [live, reserved] {
            world.allocator.set_generation_for_test(entity, u32::MAX);
            let exhausted = world.entity_from_slot(entity.slot());
            assert!(matches!(
                world.commit_despawn(exhausted),
                Err(WorldError::Allocator(
                    WorldAllocatorError::GenerationOverflow
                ))
            ));
            assert!(!world.is_alive(exhausted));
        }
    }

    #[test]
    fn required_resource_stays_locked_until_dead_lease_is_pruned() {
        use crate::{stage, ScheduleBuilder, System};

        #[derive(Debug, PartialEq)]
        struct Score(i32);

        let mut builder = WorldBuilder::new();
        builder.insert_resource(Score(1));
        let mut world = builder.build().expect("build");
        let mut builder = ScheduleBuilder::standard();
        builder
            .add_system(System::new("score", stage::UPDATE, |_, _| {}).requires_resource::<Score>())
            .expect("add");
        let schedule = builder.build(&mut world).expect("schedule");
        world.prune_dead_execution_lease();
        assert!(matches!(
            world.remove_resource::<Score>(),
            Err(WorldError::ResourceInUse { .. })
        ));
        drop(schedule);
        assert!(matches!(
            world.remove_resource::<Score>(),
            Err(WorldError::ResourceInUse { .. })
        ));
        world.prune_dead_execution_lease();
        assert_eq!(
            world.remove_resource::<Score>().expect("remove"),
            Some(Score(1))
        );
    }

    #[test]
    fn from_parts_rejects_world_running() {
        let mut world = test_world();
        world
            .begin_run(crate::operation::StageOperation::Update)
            .expect("run");
        let mut idle = test_world();
        let schedule = crate::schedule::ScheduleBuilder::standard()
            .build(&mut idle)
            .expect("schedule");
        assert!(matches!(
            crate::app::App::from_parts(world, schedule),
            Err(crate::schedule::BuildError::WorldRunning)
        ));
    }

    #[test]
    fn commit_insert_erased_tag_and_remove_tag_via_index() {
        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Player>(ComponentOptions::tag())
            .expect("tag");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        let index = tag.index() as u32;
        let tick = ChangeTick::from_raw(1);
        world.commit_insert_erased(entity, index, tick, |_, _| true);
        assert!(world.has_tag(entity, &tag).expect("tagged"));
        world
            .commit_remove_index(entity, index, tick)
            .expect("remove tag");
        assert!(!world.has_tag(entity, &tag).expect("removed"));
    }

    #[test]
    fn map_allocator_error_maps_not_live_to_stale_entity() {
        let mut world = test_world();
        let reserved = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        assert!(matches!(
            world.despawn(reserved),
            Err(WorldError::EntityNotLive { .. })
        ));
    }

    struct FailingBundle;

    impl Bundle for FailingBundle {
        fn write(self, writer: &mut BundleWriter<'_>) -> Result<(), WorldError> {
            let entity = writer.test_entity();
            writer
                .test_world()
                .allocator_mut()
                .set_generation_for_test(entity, entity.generation().wrapping_add(1));
            Err(WorldError::WrongStorageKind {
                name: String::from("bundle write failed"),
            })
        }
    }

    #[test]
    fn spawn_bundle_rollback_maps_allocator_error_on_stale_free() {
        let mut world = test_world();
        assert!(matches!(
            world.spawn_bundle(FailingBundle),
            Err(WorldError::StaleEntity { .. })
        ));
    }

    #[test]
    fn fixed_step_round_trips_through_world_accessor() {
        use core::time::Duration;

        use crate::time::FixedStep;

        let mut world = test_world();
        assert!(world.fixed_step().is_none());
        let step = FixedStep {
            index: 0,
            delta: Duration::from_millis(16),
            steps: 1,
        };
        world.set_fixed_step(Some(step));
        assert_eq!(world.fixed_step(), Some(step));
    }

    #[test]
    fn command_target_rejects_foreign_entities() {
        let first = test_world();
        let mut second = test_world();
        let foreign = second.spawn().expect("foreign");
        assert!(matches!(
            first.ensure_command_target(foreign),
            Err(WorldError::EntityOwnerMismatch { .. })
        ));
    }

    #[test]
    fn world_tick_test_setter_updates_raw_tick() {
        let mut world = test_world();
        world.set_world_tick_for_test(17);
        assert_eq!(world.world_tick().raw(), 17);
    }

    #[test]
    fn component_topology_bump_updates_registered_revision() {
        let mut builder = WorldBuilder::new();
        let component = builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("component");
        let mut world = builder.build().expect("world");
        let before = world.query_component_revisions[component.index()];
        world.bump_component_query_topology(component.index());
        assert_eq!(
            world.query_component_revisions[component.index()],
            before + 1
        );
        world.bump_component_query_topology(usize::MAX);
        let entity = world.spawn().expect("spawn");
        world.emit_component_added(entity, usize::MAX);
    }
}
