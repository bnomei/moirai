//! Deferred command queue, preflight validation, and the [`Commands`] facade.
//!
//! Structural changes enqueue as [`CommandOp`] variants and apply during flush after
//! batch validation against live and reserved entity state.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::any::{Any, TypeId};

use crate::component::{type_bits, TypeDirectory};
use crate::entity::{AllocatorError, EntityAllocator, EntityId};
use crate::storage::put;
use crate::time::ChangeTick;
use crate::world::{Bundle, BundleWriter, FlushError, World, WorldError, WorldOwner};

const MAX_RETAINED_COMMAND_BYTES: usize = 256 * 1024;

pub(crate) struct CommandQueue {
    batch: Batch,
    owner: Option<WorldOwner>,
    components: Vec<(Option<TypeId>, bool)>,
    directory: TypeDirectory,
    preflight_scratch: PreflightScratch,
    /// Operation where preflight must resume validation.
    recheck_from: Option<usize>,
}

/// Queued operations and the values of their inserts.
#[derive(Default)]
pub(crate) struct Batch {
    pub(crate) ops: Vec<CommandOp>,
    /// Values in queue order, one list per component that has been inserted before.
    values: Vec<Option<Box<dyn QueuedValues>>>,
    /// Heap bytes held by `values`.
    value_bytes: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum CommandOp {
    SpawnReserved {
        entity: EntityId,
        /// Hash of the tuple bundle that is written first, if any.
        bundle: u32,
    },
    Despawn {
        entity: EntityId,
    },
    Insert {
        entity: EntityId,
        component_index: u32,
    },
    InsertTag {
        entity: EntityId,
        component_index: u32,
    },
    Remove {
        entity: EntityId,
        component_index: u32,
    },
}

pub(crate) trait ErasedComponentValue: Any {
    /// Returns `true` for a new row. Replacing a value drops the old one here.
    fn store(self: Box<Self>, values: &mut dyn Any, row: usize) -> bool;

    fn enqueue(
        self: Box<Self>,
        queue: &mut CommandQueue,
        entity: EntityId,
        component_index: usize,
    ) -> Result<(), WorldError>;
}

impl<T: 'static> ErasedComponentValue for T {
    fn store(self: Box<Self>, values: &mut dyn Any, row: usize) -> bool {
        put(values, row, *self).is_none()
    }

    fn enqueue(
        self: Box<Self>,
        queue: &mut CommandQueue,
        entity: EntityId,
        component_index: usize,
    ) -> Result<(), WorldError> {
        queue.enqueue_at(entity, component_index, *self)
    }
}

/// Queued values of one component type.
trait QueuedValues {
    fn as_any_mut(&mut self) -> &mut dyn Any;

    /// Moves the oldest value to `row`. Returns `true` for a new row. Replacing a value drops
    /// the old one here.
    fn store_first(&mut self, stored: &mut dyn Any, row: usize) -> bool;

    /// Removes the newest value, if any, and returns it when it has a destructor.
    fn take_last(&mut self) -> Option<Box<dyn Any>>;
}

impl<T: 'static> QueuedValues for VecDeque<T> {
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn store_first(&mut self, stored: &mut dyn Any, row: usize) -> bool {
        let value = self.pop_front().expect("queued insert has a value");
        put(stored, row, value).is_none()
    }

    fn take_last(&mut self) -> Option<Box<dyn Any>> {
        let value = self.pop_back()?;
        core::mem::needs_drop::<T>().then(|| Box::new(value) as Box<dyn Any>)
    }
}

impl Batch {
    /// Queues an insert if component `index` has a list for this type, or returns the value.
    #[inline(always)]
    fn try_insert<T: 'static>(&mut self, entity: EntityId, index: usize, value: T) -> Option<T> {
        let values = match self.values.get_mut(index) {
            Some(Some(values)) => values.as_any_mut().downcast_mut::<VecDeque<T>>(),
            _ => None,
        };
        let Some(values) = values else {
            return Some(value);
        };
        // Acquire the op slot before publishing either length. The final push cannot grow.
        if self.ops.len() == self.ops.capacity() {
            self.ops.reserve(1);
        }
        let before = values.capacity();
        values.push_back(value);
        if values.capacity() != before {
            self.value_bytes += (values.capacity() - before) * core::mem::size_of::<T>();
        }
        self.ops.push(CommandOp::Insert {
            entity,
            component_index: index as u32,
        });
        None
    }

    /// Drops the operations from `len` on. Their remaining values drop in queue order.
    fn truncate(&mut self, len: usize) {
        let mut dropped = Vec::new();
        while self.ops.len() > len {
            if let Some(CommandOp::Insert {
                component_index, ..
            }) = self.ops.pop()
            {
                // A commit that stopped early has already taken the values before it.
                let values = self.values[component_index as usize].as_mut();
                dropped.extend(values.and_then(|values| values.take_last()));
            }
        }
        dropped.reverse();
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        self.truncate(0);
    }
}

impl CommandQueue {
    pub fn new() -> Self {
        Self {
            batch: Batch::default(),
            owner: None,
            components: Vec::new(),
            directory: TypeDirectory::default(),
            preflight_scratch: PreflightScratch::default(),
            recheck_from: None,
        }
    }

    /// Captures the world's sealed component schema for deferred writes. The
    /// directory refers to positions in `components`, including gaps for untyped tags.
    pub(crate) fn configured(
        owner: WorldOwner,
        components: Vec<(Option<TypeId>, bool)>,
        directory: TypeDirectory,
    ) -> Self {
        Self {
            batch: Batch::default(),
            owner: Some(owner),
            components,
            directory,
            preflight_scratch: PreflightScratch::default(),
            recheck_from: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.batch.ops.is_empty()
    }

    pub fn push(&mut self, op: CommandOp) {
        debug_assert!(!matches!(op, CommandOp::Insert { .. }));
        if matches!(op, CommandOp::Despawn { .. }) && self.recheck_from.is_none() {
            self.recheck_from = Some(self.checkpoint());
        }
        self.batch.ops.push(op);
    }

    /// Marks the spawn queued last, if any, with the bundle whose inserts follow.
    #[inline(always)]
    pub(crate) fn begin_bundle(&mut self, bundle: TypeId) {
        if let Some(CommandOp::SpawnReserved { bundle: hash, .. }) = self.batch.ops.last_mut() {
            *hash = type_bits(bundle) as u32;
        }
    }

    /// Invalidate the checked prefix after a target may have been freed outside the queue.
    pub(crate) fn recheck_all(&mut self) {
        if !self.is_empty() {
            self.recheck_from = Some(0);
        }
    }

    pub(crate) fn owner(&self) -> &WorldOwner {
        self.owner
            .as_ref()
            .expect("world command queue is configured with an owner")
    }

    pub(crate) fn is_tag_component(&self, component_index: usize) -> bool {
        self.components
            .get(component_index)
            .map(|(_, is_tag)| *is_tag)
            .unwrap_or(false)
    }

    #[inline(never)]
    fn find(&self, wanted: TypeId) -> Option<(u32, bool)> {
        if let Some(index) = self.directory.candidate(wanted) {
            if let Some(&(type_id, is_tag)) = self.components.get(index) {
                if type_id == Some(wanted) {
                    return Some((index as u32, is_tag));
                }
            }
        }
        self.search(wanted)
    }

    #[inline(never)]
    fn search(&self, wanted: TypeId) -> Option<(u32, bool)> {
        let type_at = |index: usize| self.components[index].0;
        let index = self
            .directory
            .search(wanted, self.components.len(), type_at)?;
        Some((index as u32, self.components[index].1))
    }

    pub(crate) fn enqueue_insert<T: 'static>(
        &mut self,
        entity: EntityId,
        value: T,
    ) -> Result<(), WorldError> {
        let candidate = self.directory.candidate(TypeId::of::<T>());
        self.enqueue_at(entity, candidate.unwrap_or(usize::MAX), value)
    }

    /// `candidate` may name another component. Its list then has another type or is missing.
    fn enqueue_at<T: 'static>(
        &mut self,
        entity: EntityId,
        candidate: usize,
        value: T,
    ) -> Result<(), WorldError> {
        let (mut index, mut value) = (candidate, value);
        while let Some(rest) = self.batch.try_insert(entity, index, value) {
            let list = || Box::new(VecDeque::<T>::new()) as Box<dyn QueuedValues>;
            let Some(found) = self.find(TypeId::of::<T>()) else {
                return Err(unregistered(core::any::type_name::<T>()));
            };
            if self.open_or_tag(entity, found, list) {
                return Ok(());
            }
            (index, value) = (found.0 as usize, rest);
        }
        Ok(())
    }

    /// Queues the insert of a tag and returns true, or makes sure that a component has a list.
    #[inline(never)]
    fn open_or_tag(
        &mut self,
        entity: EntityId,
        (component_index, is_tag): (u32, bool),
        list: fn() -> Box<dyn QueuedValues>,
    ) -> bool {
        if is_tag {
            self.push(CommandOp::InsertTag {
                entity,
                component_index,
            });
            return true;
        }
        let index = component_index as usize;
        let lists = &mut self.batch.values;
        if index >= lists.len() {
            lists.resize_with(index + 1, || None);
        }
        lists[index].get_or_insert_with(list);
        false
    }

    pub(crate) fn enqueue_dynamic_insert(
        &mut self,
        entity: EntityId,
        component_index: usize,
        value: Box<dyn ErasedComponentValue>,
    ) -> Result<(), WorldError> {
        let (expected_type, is_tag) = self.components.get(component_index).ok_or_else(|| {
            WorldError::UnregisteredComponent {
                name: alloc::format!("component {component_index}"),
            }
        })?;
        if *is_tag || *expected_type != Some(value.as_ref().type_id()) {
            return Err(WorldError::WrongStorageKind {
                name: alloc::format!("component {component_index}"),
            });
        }
        value.enqueue(self, entity, component_index)
    }

    pub(crate) fn enqueue_tag(
        &mut self,
        entity: EntityId,
        component_index: usize,
    ) -> Result<(), WorldError> {
        if !self.is_tag_component(component_index) {
            return Err(WorldError::WrongStorageKind {
                name: alloc::format!("component {component_index}"),
            });
        }
        self.batch.ops.push(CommandOp::InsertTag {
            entity,
            component_index: component_index as u32,
        });
        Ok(())
    }

    pub(crate) fn enqueue_remove<T: 'static>(
        &mut self,
        entity: EntityId,
    ) -> Result<(), WorldError> {
        let Some((component_index, _)) = self.find(TypeId::of::<T>()) else {
            return Err(unregistered(core::any::type_name::<T>()));
        };
        self.push(CommandOp::Remove {
            entity,
            component_index,
        });
        Ok(())
    }

    pub fn discard(&mut self, allocator: &mut EntityAllocator) -> Result<(), WorldError> {
        self.recheck_all();
        for op in &self.batch.ops {
            if let CommandOp::SpawnReserved { entity, .. } = op {
                allocator
                    .release_reserved(*entity)
                    .map_err(|error| map_allocator_error(*entity, error))?;
            }
        }
        self.recheck_from = None;
        self.batch.truncate(0);
        self.trim_empty_scratch_to_budget();
        Ok(())
    }

    pub(crate) fn take_preflight_scratch(&mut self) -> PreflightScratch {
        core::mem::take(&mut self.preflight_scratch)
    }

    pub(crate) fn restore_preflight_scratch(&mut self, mut scratch: PreflightScratch) {
        scratch.reset();
        if scratch.retained_bytes() <= MAX_RETAINED_COMMAND_BYTES {
            self.preflight_scratch = scratch;
        }
    }

    /// Targets are valid when queued. Replay from the first despawn unless an external
    /// change invalidated the entire batch via [`Self::recheck_all`].
    pub fn preflight(
        &self,
        world: &World,
        scratch: &mut PreflightScratch,
    ) -> Result<(), FlushError> {
        let mut live = LiveSet::new(world, scratch);
        let from = self.recheck_from.unwrap_or(self.checkpoint());
        debug_assert_eq!(self.check(&mut live, 0, from), Ok(()));
        self.check(&mut live, from, self.checkpoint())
    }

    fn check(&self, live: &mut LiveSet<'_>, first: usize, end: usize) -> Result<(), FlushError> {
        for (index, op) in self.batch.ops[..end].iter().enumerate().skip(first) {
            if let Err(detail) = op.preflight(live) {
                return Err(FlushError::CommandValidation { index, detail });
            }
        }
        Ok(())
    }

    pub fn take_batch(&mut self) -> Batch {
        self.recheck_from = None;
        core::mem::take(&mut self.batch)
    }

    /// Keeps the buffers of a batch whose values have all been taken.
    pub fn restore_batch(&mut self, mut batch: Batch) {
        batch.ops.clear();
        self.batch = batch;
        self.trim_empty_scratch_to_budget();
    }

    pub fn truncate(&mut self, len: usize) {
        self.batch.truncate(len);
        if self.is_empty() {
            self.trim_empty_scratch_to_budget();
        }
    }

    pub fn checkpoint(&self) -> usize {
        self.batch.ops.len()
    }

    fn trim_empty_scratch_to_budget(&mut self) {
        if self.retained_scratch_bytes() > MAX_RETAINED_COMMAND_BYTES {
            self.batch = Batch::default();
            self.preflight_scratch = PreflightScratch::default();
        }
    }

    fn retained_scratch_bytes(&self) -> usize {
        self.batch
            .ops
            .capacity()
            .saturating_mul(core::mem::size_of::<CommandOp>())
            .saturating_add(self.batch.value_bytes)
            .saturating_add(self.preflight_scratch.retained_bytes())
    }

    #[cfg(test)]
    pub(crate) fn retained_scratch_bytes_for_test(&self) -> usize {
        self.retained_scratch_bytes()
    }
}

impl CommandOp {
    fn preflight(&self, live: &mut LiveSet<'_>) -> Result<(), String> {
        let world = live.world;
        match self {
            Self::SpawnReserved { entity, .. } => {
                if !world.allocator_is_reserved(*entity) {
                    return Err(String::from("spawn target is not reserved"));
                }
                live.insert(*entity);
                Ok(())
            }
            Self::Despawn { entity } => {
                if !live.contains(*entity) {
                    return Err(String::from("despawn target is not live in batch"));
                }
                live.remove(*entity);
                Ok(())
            }
            Self::Insert { entity, .. } => {
                if !live.contains(*entity) {
                    return Err(String::from("insert target is not live in batch"));
                }
                Ok(())
            }
            Self::InsertTag {
                entity,
                component_index,
            } => {
                if !live.contains(*entity) {
                    return Err(String::from("insert target is not live in batch"));
                }
                world.validate_tag(*component_index)
            }
            Self::Remove { entity, .. } => {
                if !live.contains(*entity) {
                    return Err(String::from("remove target is not live in batch"));
                }
                Ok(())
            }
        }
    }

    pub(crate) fn component_added_to(&self, target: EntityId) -> Option<u32> {
        match *self {
            Self::Insert {
                entity,
                component_index,
            }
            | Self::InsertTag {
                entity,
                component_index,
            } if entity == target => Some(component_index),
            _ => None,
        }
    }
}

impl Batch {
    /// Moves the oldest queued value of a component to `row`. Returns `true` for a new row.
    #[inline]
    pub(crate) fn store_first(&mut self, component: u32, stored: &mut dyn Any, row: usize) -> bool {
        let values = self.values[component as usize].as_mut();
        let values = values.expect("queued insert has a value");
        values.store_first(stored, row)
    }

    /// Applies the operation at `at`. Inserts take their values in queue order.
    #[inline(always)]
    pub(crate) fn commit(
        &mut self,
        at: usize,
        world: &mut World,
        tick: ChangeTick,
    ) -> Result<(), WorldError> {
        match self.ops[at] {
            CommandOp::SpawnReserved { entity, .. } => world.commit_reserved_spawn(entity, tick),
            CommandOp::Despawn { entity } => world.commit_despawn(entity),
            CommandOp::Insert {
                entity,
                component_index,
            } => {
                world.commit_insert_erased(entity, component_index, tick, |stored, row| {
                    self.store_first(component_index, stored, row)
                });
                Ok(())
            }
            CommandOp::InsertTag {
                entity,
                component_index,
            } => world.commit_insert_tag_index(entity, component_index, tick),
            CommandOp::Remove {
                entity,
                component_index,
            } => world.commit_remove_index(entity, component_index, tick),
        }
    }
}

#[derive(Default)]
pub(crate) struct PreflightScratch {
    base_slot: usize,
    transitions: Vec<u64>,
    touched_slots: Vec<usize>,
}

impl PreflightScratch {
    // Grow left by at least the current width (until slot zero), so a descending
    // run moves existing transitions only a linear number of times in total.
    fn grow_for(&mut self, slot: usize) -> usize {
        if self.touched_slots.is_empty() {
            self.base_slot = slot;
            self.transitions.clear();
        } else if slot < self.base_slot {
            let len = self.transitions.len();
            let new_base = slot.min(self.base_slot.saturating_sub(len));
            let shift = self.base_slot - new_base;
            self.transitions.resize(shift + len, 0);
            self.transitions.copy_within(..len, shift);
            self.transitions[..shift.min(len)].fill(0);
            self.base_slot = new_base;
            return slot - new_base;
        }
        let offset = slot - self.base_slot;
        self.transitions.resize(offset + 1, 0);
        offset
    }

    fn reset(&mut self) {
        for slot in self.touched_slots.drain(..) {
            self.transitions[slot - self.base_slot] = 0;
        }
    }

    fn retained_bytes(&self) -> usize {
        self.transitions
            .capacity()
            .saturating_mul(core::mem::size_of::<u64>())
            .saturating_add(
                self.touched_slots
                    .capacity()
                    .saturating_mul(core::mem::size_of::<usize>()),
            )
    }
}

struct LiveSet<'a> {
    world: &'a World,
    scratch: &'a mut PreflightScratch,
}

impl<'a> LiveSet<'a> {
    fn new(world: &'a World, scratch: &'a mut PreflightScratch) -> Self {
        debug_assert!(scratch.touched_slots.is_empty());
        Self { world, scratch }
    }

    fn contains(&self, entity: EntityId) -> bool {
        if !self.world.owns_entity(entity) {
            return false;
        }
        // The window never wraps: a slot below its base subtracts to an out-of-range offset.
        let offset = (entity.slot() as usize).wrapping_sub(self.scratch.base_slot);
        let transition = self.scratch.transitions.get(offset).copied().unwrap_or(0);
        if transition >> 1 == u64::from(entity.generation()) {
            transition & 1 != 0
        } else {
            self.world.is_alive(entity) || self.world.allocator_is_reserved(entity)
        }
    }

    fn insert(&mut self, entity: EntityId) {
        self.set(entity, true);
    }

    fn remove(&mut self, entity: EntityId) {
        self.set(entity, false);
    }

    fn set(&mut self, entity: EntityId, live: bool) {
        let slot = entity.slot() as usize;
        let mut offset = slot.wrapping_sub(self.scratch.base_slot);
        if offset >= self.scratch.transitions.len() {
            offset = self.scratch.grow_for(slot);
        }
        if self.scratch.transitions[offset] == 0 {
            self.scratch.touched_slots.push(slot);
        }
        self.scratch.transitions[offset] = (u64::from(entity.generation()) << 1) | u64::from(live);
    }
}

/// Deferred structural mutations borrowed from an idle world or a non-render system.
///
/// Spawn reserves an entity immediately; commit happens at the next flush boundary.
pub struct Commands<'w> {
    world: &'w mut World,
}

impl<'w> Commands<'w> {
    pub(crate) fn new(world: &'w mut World) -> Self {
        Self { world }
    }

    /// Reserves a new entity and queues spawn commit at the next flush.
    pub fn spawn(&mut self) -> Result<EntityId, WorldError> {
        self.world.ensure_mutable()?;
        let entity = self.world.allocator_mut().reserve();
        self.world
            .command_queue_mut()
            .push(CommandOp::SpawnReserved { entity, bundle: 0 });
        Ok(entity)
    }

    /// Reserves an entity and queues bundle writes, rolling back on a returned write error.
    /// A panicking bundle or payload destructor can interrupt rollback.
    pub fn spawn_bundle<B: Bundle>(&mut self, bundle: B) -> Result<EntityId, WorldError> {
        let queue_len = self.world.command_queue_mut().checkpoint();
        let entity = self.spawn()?;
        match bundle.write(&mut BundleWriter::for_validated_target(
            self.world.command_queue_mut(),
            entity,
        )) {
            Ok(()) => Ok(entity),
            Err(error) => {
                self.rollback_deferred_spawn(entity, queue_len)?;
                Err(error)
            }
        }
    }

    fn rollback_deferred_spawn(
        &mut self,
        entity: EntityId,
        queue_len: usize,
    ) -> Result<(), WorldError> {
        self.world.command_queue_mut().truncate(queue_len);
        self.world
            .allocator_mut()
            .release_reserved(entity)
            .map_err(|allocator_error| map_allocator_error(entity, allocator_error))?;
        Ok(())
    }

    #[inline(never)]
    fn check_target(&self, entity: EntityId) -> Result<(), WorldError> {
        self.world.ensure_mutable()?;
        self.world.ensure_command_target(entity)
    }

    /// Queues despawn for a live or reserved entity target.
    pub fn despawn(&mut self, entity: EntityId) -> Result<(), WorldError> {
        self.check_target(entity)?;
        self.world
            .command_queue_mut()
            .push(CommandOp::Despawn { entity });
        Ok(())
    }

    /// Queues component insertion for a live or reserved entity target.
    pub fn insert<T: 'static>(&mut self, entity: EntityId, value: T) -> Result<(), WorldError> {
        self.check_target(entity)?;
        self.world.command_queue_mut().enqueue_insert(entity, value)
    }

    /// Queues component removal for a live or reserved entity target.
    pub fn remove<T: 'static>(&mut self, entity: EntityId) -> Result<(), WorldError> {
        self.check_target(entity)?;
        self.world.command_queue_mut().enqueue_remove::<T>(entity)
    }

    /// Queues bundle writes for an existing live or reserved entity target.
    pub fn insert_bundle<B: Bundle>(
        &mut self,
        entity: EntityId,
        bundle: B,
    ) -> Result<(), WorldError> {
        self.check_target(entity)?;
        let queue_len = self.world.command_queue_mut().checkpoint();
        match bundle.write(&mut BundleWriter::for_validated_target(
            self.world.command_queue_mut(),
            entity,
        )) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.world.command_queue_mut().truncate(queue_len);
                Err(error)
            }
        }
    }
}

#[cold]
#[inline(never)]
fn unregistered(name: &str) -> WorldError {
    WorldError::UnregisteredComponent {
        name: String::from(name),
    }
}

fn map_allocator_error(entity: EntityId, error: AllocatorError) -> WorldError {
    match error {
        AllocatorError::GenerationOverflow => {
            WorldError::Allocator(crate::world::WorldAllocatorError::GenerationOverflow)
        }
        AllocatorError::SlotRetired => {
            WorldError::Allocator(crate::world::WorldAllocatorError::SlotRetired)
        }
        AllocatorError::StaleEntity | AllocatorError::DoubleFree | AllocatorError::NotLive => {
            WorldError::StaleEntity { entity }
        }
    }
}

impl Default for CommandQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::world::WorldBuilder;
    use alloc::vec;

    #[derive(Clone, Copy)]
    struct Health(#[allow(dead_code)] i32);

    struct Marker;

    fn world_with_health() -> World {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("health");
        builder.build().expect("build")
    }

    fn queue_with_health() -> CommandQueue {
        CommandQueue::configured(
            WorldOwner::new(),
            vec![(Some(TypeId::of::<Health>()), false)],
            TypeDirectory::default(),
        )
    }

    fn preflight(queue: &mut CommandQueue, world: &World) -> Result<(), FlushError> {
        // These queues are filled without the checks of the public commands.
        queue.recheck_all();
        let mut scratch = PreflightScratch::default();
        queue.preflight(world, &mut scratch)
    }

    #[test]
    fn malformed_payload_flush_detail_and_rollback() {
        let mut builder = WorldBuilder::new();
        let value = builder
            .register_component::<Health>(ComponentOptions::sparse())
            .unwrap();
        let mut world = builder.build().unwrap();
        let live = world.spawn().unwrap();
        let tick = world.change_tick();
        for (index, detail) in [
            (
                value.index() as u32,
                r#"WrongStorageKind { name: "component 0" }"#,
            ),
            (
                u32::MAX,
                r#"UnregisteredComponent { name: "component 4294967295" }"#,
            ),
        ] {
            let mut commands = world.commands().unwrap();
            let reserved = commands.spawn().unwrap();
            commands.insert(live, Health(7)).unwrap();
            // Public enqueue rejects malformed inserts before they can reach flush.
            let queue = world.command_queue_mut();
            queue.push(CommandOp::InsertTag {
                entity: reserved,
                component_index: index,
            });
            queue.recheck_all();
            assert_eq!(
                world.flush(),
                Err(WorldError::Flush(FlushError::CommandValidation {
                    index: 2,
                    detail: String::from(detail),
                }))
            );
            assert_eq!(world.change_tick(), tick);
            assert_eq!(world.command_queue_mut().checkpoint(), 0);
            assert!(world.get::<Health>(live).unwrap().is_none());
            assert!(!world.allocator_is_reserved(reserved));
            assert!(!world.is_alive(reserved));
        }
    }

    #[test]
    fn failed_spawn_rollback_reports_generation_exhaustion() {
        let mut world = world_with_health();
        let id = world.commands().unwrap().spawn().unwrap();
        world.allocator_mut().set_generation_for_test(id, u32::MAX);
        let exhausted = world.entity_from_slot(id.slot());
        assert!(matches!(
            world
                .commands()
                .unwrap()
                .rollback_deferred_spawn(exhausted, 0),
            Err(WorldError::Allocator(
                crate::world::WorldAllocatorError::GenerationOverflow
            ))
        ));
        assert!(!world.has_pending_commands());
    }

    #[test]
    fn preflight_rejects_invalid_spawn_insert_and_remove_targets() {
        let mut world = world_with_health();
        let live = world.spawn().expect("live");
        let stale = EntityId::from_parts(99, 1);
        let mut queue = CommandQueue::new();
        queue.push(CommandOp::SpawnReserved {
            entity: live,
            bundle: 0,
        });
        assert!(matches!(
            preflight(&mut queue, &world),
            Err(FlushError::CommandValidation { .. })
        ));

        queue = queue_with_health();
        queue.enqueue_insert(stale, Health(1)).expect("queue");
        assert!(matches!(
            preflight(&mut queue, &world),
            Err(FlushError::CommandValidation { .. })
        ));

        queue = CommandQueue::new();
        queue.push(CommandOp::InsertTag {
            entity: stale,
            component_index: 0,
        });
        assert!(matches!(
            preflight(&mut queue, &world),
            Err(FlushError::CommandValidation { .. })
        ));

        queue = CommandQueue::new();
        queue.push(CommandOp::Remove {
            entity: stale,
            component_index: 0,
        });
        assert!(matches!(
            preflight(&mut queue, &world),
            Err(FlushError::CommandValidation { .. })
        ));
    }

    #[test]
    fn preflight_dedupes_live_set_for_duplicate_reserved_spawns() {
        let mut world = WorldBuilder::new().build().expect("world");
        let reserved = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        let mut queue = CommandQueue::new();
        queue.push(CommandOp::SpawnReserved {
            entity: reserved,
            bundle: 0,
        });
        queue.push(CommandOp::SpawnReserved {
            entity: reserved,
            bundle: 0,
        });
        preflight(&mut queue, &world).expect("valid batch");
    }

    #[test]
    fn preflight_overlay_preserves_order_and_generation_checks() {
        let mut world = world_with_health();
        let live = world.spawn().expect("live");
        let mut queue = queue_with_health();
        queue.push(CommandOp::Despawn { entity: live });
        queue.enqueue_insert(live, Health(1)).expect("queue");
        assert_eq!(
            preflight(&mut queue, &world),
            Err(FlushError::CommandValidation {
                index: 1,
                detail: String::from("insert target is not live in batch"),
            })
        );

        let stale = live.with_generation(live.generation() + 1);
        let mut stale_queue = CommandQueue::new();
        stale_queue.push(CommandOp::Despawn { entity: stale });
        assert_eq!(
            preflight(&mut stale_queue, &world),
            Err(FlushError::CommandValidation {
                index: 0,
                detail: String::from("despawn target is not live in batch"),
            })
        );
    }

    #[test]
    fn helper_errors_and_default_queue() {
        let entity = EntityId::from_parts(1, 1);
        assert!(matches!(
            map_allocator_error(entity, AllocatorError::StaleEntity),
            WorldError::StaleEntity { .. }
        ));
        assert!(matches!(
            map_allocator_error(entity, AllocatorError::GenerationOverflow),
            WorldError::Allocator(crate::world::WorldAllocatorError::GenerationOverflow)
        ));
        assert!(matches!(
            map_allocator_error(entity, AllocatorError::SlotRetired),
            WorldError::Allocator(crate::world::WorldAllocatorError::SlotRetired)
        ));
        assert!(CommandQueue::default().is_empty());
    }

    #[test]
    fn live_set_push_tracks_entities_not_seen_yet() {
        let mut world = WorldBuilder::new().build().expect("world");
        let entity = world.spawn().expect("entity");
        world.despawn(entity).expect("despawn");
        let mut scratch = PreflightScratch::default();
        let mut live = LiveSet::new(&world, &mut scratch);
        live.insert(entity);
        assert!(live.contains(entity));
    }

    #[test]
    fn preflight_scratch_rebases_without_losing_or_replaying_transitions() {
        let world = WorldBuilder::new().build().expect("world");
        let id = |slot| EntityId::from_owned_parts(world.owner().token(), slot, 1);
        let mut scratch = PreflightScratch::default();
        for base in [32_768, 80_000] {
            let mut live = LiveSet::new(&world, &mut scratch);
            live.insert(id(base + 3));
            live.insert(id(base));
            for slot in [base - 1, base - 2, base + 1, base - 512] {
                assert!(!live.contains(id(slot)));
                live.insert(id(slot));
            }
            live.remove(id(base - 1));
            assert!(!live.contains(id(base - 1)));
            for slot in [base, base + 3, base - 2, base + 1, base - 512] {
                assert!(live.contains(id(slot)));
            }
            scratch.reset();
            let live = LiveSet::new(&world, &mut scratch);
            assert!(!live.contains(id(base)));
            assert!(!live.contains(id(base - 512)));
        }
    }

    #[test]
    fn configured_enqueue_helpers_cover_tags_values_and_errors() {
        let owner = WorldOwner::new();
        let entity = EntityId::from_parts(1, 1);
        let mut queue = CommandQueue::configured(
            owner.clone(),
            vec![(Some(TypeId::of::<Health>()), false), (None, true)],
            TypeDirectory::default(),
        );

        assert!(queue.owner().same(&owner));
        queue
            .enqueue_insert(entity, Health(1))
            .expect("typed value");
        queue
            .enqueue_dynamic_insert(entity, 0, Box::new(Health(2)))
            .expect("dynamic value");
        queue.enqueue_tag(entity, 1).expect("tag");
        queue.enqueue_remove::<Health>(entity).expect("remove");
        assert_eq!(queue.checkpoint(), 4);

        assert!(matches!(
            queue.enqueue_insert(entity, 3_u32),
            Err(WorldError::UnregisteredComponent { .. })
        ));
        assert!(matches!(
            queue.enqueue_dynamic_insert(entity, 99, Box::new(Health(3))),
            Err(WorldError::UnregisteredComponent { .. })
        ));
        assert!(matches!(
            queue.enqueue_dynamic_insert(entity, 1, Box::new(Health(4))),
            Err(WorldError::WrongStorageKind { .. })
        ));
        assert!(matches!(
            queue.enqueue_dynamic_insert(entity, 0, Box::new(3_u32)),
            Err(WorldError::WrongStorageKind { .. })
        ));
        assert!(matches!(
            queue.enqueue_tag(entity, 0),
            Err(WorldError::WrongStorageKind { .. })
        ));
        assert!(matches!(
            queue.enqueue_remove::<u32>(entity),
            Err(WorldError::UnregisteredComponent { .. })
        ));

        let mut typed_tag = CommandQueue::configured(
            owner,
            vec![(Some(TypeId::of::<Marker>()), true)],
            TypeDirectory::default(),
        );
        typed_tag
            .enqueue_insert(entity, Marker)
            .expect("typed tag insert");
        assert!(matches!(
            typed_tag.batch.ops[0],
            CommandOp::InsertTag { .. }
        ));

        let scratch = typed_tag.take_preflight_scratch();
        typed_tag.restore_preflight_scratch(scratch);
        assert_eq!(typed_tag.preflight_scratch.retained_bytes(), 0);

        let mut oversized = PreflightScratch::default();
        oversized.transitions.reserve(MAX_RETAINED_COMMAND_BYTES);
        typed_tag.restore_preflight_scratch(oversized);
        assert_eq!(typed_tag.preflight_scratch.retained_bytes(), 0);
    }
}
