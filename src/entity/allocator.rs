//! Generational entity allocator with explicit free, reserved, live, and retired slot states.
//!
//! Used internally by [`crate::world::World`] spawn, reserve, commit, and despawn paths.

use alloc::vec::Vec;

use super::EntityId;
use crate::storage::StoreBits;

const INITIAL_GENERATION: u32 = 1;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[allow(dead_code)]
enum SlotState {
    Free,
    Reserved,
    Live,
    Retired,
}

#[derive(Copy, Clone)]
struct Slot {
    generation: u32,
    state: SlotState,
}

/// Generational entity allocator with explicit occupancy states.
#[allow(dead_code)]
pub(crate) struct EntityAllocator {
    owner: u32,
    slots: Vec<Slot>,
    /// Current generation for live slots; zero for all other states. Entity generations are nonzero.
    live: Vec<u32>,
    stores: StoreBits,
    free: Vec<u32>,
    next: u32,
    live_count: u32,
    reserved_count: u32,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) enum AllocatorError {
    StaleEntity,
    DoubleFree,
    NotLive,
    SlotRetired,
    GenerationOverflow,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub(crate) struct AllocatorCounts {
    pub live: u32,
    pub reserved: u32,
    pub free: u32,
    pub retired: u32,
}

#[allow(dead_code)]
impl EntityAllocator {
    pub fn new() -> Self {
        Self::with_owner(0, 0)
    }

    pub(crate) fn with_owner(owner: u32, components: usize) -> Self {
        Self {
            owner,
            slots: Vec::new(),
            live: Vec::new(),
            stores: StoreBits::new(components),
            free: Vec::new(),
            next: 0,
            live_count: 0,
            reserved_count: 0,
        }
    }

    pub fn counts(&self) -> AllocatorCounts {
        let mut retired = 0u32;
        for slot in &self.slots {
            if slot.state == SlotState::Retired {
                retired += 1;
            }
        }
        AllocatorCounts {
            live: self.live_count,
            reserved: self.reserved_count,
            free: self.free.len() as u32,
            retired,
        }
    }

    pub fn alloc(&mut self) -> EntityId {
        self.alloc_live()
    }

    pub fn reserve(&mut self) -> EntityId {
        let (slot, generation) = self.acquire_slot(SlotState::Reserved);
        self.reserved_count += 1;
        EntityId::from_owned_parts(self.owner, slot, generation)
    }

    pub fn commit_reserved(&mut self, id: EntityId) -> Result<(), AllocatorError> {
        self.ensure_owner(id)?;
        let slot = id.slot() as usize;
        self.ensure_state(slot, SlotState::Reserved, id.generation())?;
        self.slots[slot].state = SlotState::Live;
        self.live[slot] = id.generation();
        self.reserved_count -= 1;
        self.live_count += 1;
        Ok(())
    }

    pub fn release_reserved(&mut self, id: EntityId) -> Result<(), AllocatorError> {
        self.ensure_owner(id)?;
        let slot = id.slot() as usize;
        self.ensure_state(slot, SlotState::Reserved, id.generation())?;
        self.reserved_count -= 1;
        self.recycle_slot(slot)
    }

    pub(crate) fn live_ids(&self) -> impl Iterator<Item = EntityId> + '_ {
        self.live
            .iter()
            .enumerate()
            .filter(|&(_, &generation)| generation != 0)
            .take(self.live_count as usize)
            .map(|(slot, &generation)| {
                EntityId::from_owned_parts(self.owner, slot as u32, generation)
            })
    }

    #[inline]
    pub fn is_alive(&self, id: EntityId) -> bool {
        id.owner() == self.owner && self.live.get(id.slot() as usize) == Some(&id.generation())
    }

    /// The entity that lives in a slot, if any.
    #[inline]
    pub(crate) fn live_id(&self, slot: u32) -> Option<EntityId> {
        let &generation = self.live.get(slot as usize)?;
        (generation != 0).then(|| EntityId::from_owned_parts(self.owner, slot, generation))
    }

    /// Reconstructs the live handle for a slot taken from component storage.
    ///
    /// The caller must supply a populated storage slot, not an arbitrary or reserved slot.
    /// World despawn removes component rows before recycling their owning slot; if a component
    /// destructor unwinds, the slot remains live and any remaining rows keep the same generation.
    #[inline]
    pub(crate) fn row_entity(&self, slot: u32) -> EntityId {
        self.row_entities()(slot)
    }

    /// Reconstructs handles from populated storage slots under [`Self::row_entity`]'s preconditions.
    #[inline(always)]
    pub(crate) fn row_entities(&self) -> impl Fn(u32) -> EntityId + '_ {
        let (owner, live) = (self.owner, &self.live[..]);
        move |slot| {
            debug_assert_eq!(self.slots[slot as usize].state, SlotState::Live);
            let generation = live.get(slot as usize).map_or(0, |&found| found);
            EntityId::from_owned_parts(owner, slot, generation)
        }
    }

    pub fn is_reserved(&self, id: EntityId) -> bool {
        if id.owner() != self.owner {
            return false;
        }
        let slot = id.slot() as usize;
        matches!(
            self.slot_state(slot),
            Some((SlotState::Reserved, generation)) if generation == id.generation()
        )
    }

    pub fn free(&mut self, id: EntityId) -> Result<(), AllocatorError> {
        self.ensure_owner(id)?;
        self.ensure_state(id.slot() as usize, SlotState::Live, id.generation())?;
        self.free_live(id)
    }

    /// [`Self::free`] for an id that is known to be alive.
    pub(crate) fn free_live(&mut self, id: EntityId) -> Result<(), AllocatorError> {
        debug_assert!(self.is_alive(id));
        self.live_count -= 1;
        self.recycle_slot(id.slot() as usize)
    }

    fn alloc_live(&mut self) -> EntityId {
        let (slot, generation) = self.acquire_slot(SlotState::Live);
        self.live_count += 1;
        EntityId::from_owned_parts(self.owner, slot, generation)
    }

    fn acquire_slot(&mut self, state: SlotState) -> (u32, u32) {
        if let Some(slot) = self.free.pop() {
            let entry = &mut self.slots[slot as usize];
            entry.state = state;
            let generation = entry.generation;
            if state == SlotState::Live {
                self.live[slot as usize] = generation;
            }
            return (slot, generation);
        }

        let slot = self.next;
        self.next = self.next.checked_add(1).expect("slot index overflow");
        let generation = INITIAL_GENERATION;
        self.slots.push(Slot { generation, state });
        self.live.push(match state {
            SlotState::Live => generation,
            _ => 0,
        });
        (slot, generation)
    }

    /// Records a new row in a sparse store for a validated entity in this allocator.
    ///
    /// Every new sparse value or tag must be recorded before lifecycle notification or any
    /// user destructor can unwind.
    pub(crate) fn note_store(&mut self, id: EntityId, index: usize) {
        self.stores.insert(id.slot(), index);
    }

    /// Records that a sparse store no longer has a row for a validated entity. Queries trust
    /// this, so it must happen before the removed value's destructor can unwind.
    pub(crate) fn forget_store(&mut self, id: EntityId, index: usize) {
        self.stores.remove(id.slot(), index);
    }

    /// Sparse stores by entity slot. Table membership is tracked by archetype location.
    #[inline]
    pub(crate) fn stores(&self) -> &StoreBits {
        &self.stores
    }

    fn recycle_slot(&mut self, slot: usize) -> Result<(), AllocatorError> {
        self.live[slot] = 0;
        let entry = &mut self.slots[slot];
        match entry.generation.checked_add(1) {
            Some(next_generation) => {
                entry.generation = next_generation;
                entry.state = SlotState::Free;
                self.free.push(slot as u32);
                Ok(())
            }
            None => {
                entry.state = SlotState::Retired;
                Err(AllocatorError::GenerationOverflow)
            }
        }
    }

    fn ensure_state(
        &self,
        slot: usize,
        expected: SlotState,
        generation: u32,
    ) -> Result<(), AllocatorError> {
        match self.slot_state(slot) {
            Some((SlotState::Retired, _)) => Err(AllocatorError::SlotRetired),
            Some((state, gen)) if state == expected && gen == generation => Ok(()),
            Some((_, gen)) if gen != generation => Err(AllocatorError::StaleEntity),
            Some((SlotState::Live, _)) if expected != SlotState::Live => {
                Err(AllocatorError::NotLive)
            }
            Some((SlotState::Free | SlotState::Reserved, _)) if expected == SlotState::Live => {
                Err(AllocatorError::StaleEntity)
            }
            Some(_) => Err(AllocatorError::NotLive),
            None => Err(AllocatorError::StaleEntity),
        }
    }

    fn ensure_owner(&self, id: EntityId) -> Result<(), AllocatorError> {
        if id.owner() == self.owner {
            Ok(())
        } else {
            Err(AllocatorError::StaleEntity)
        }
    }

    pub(crate) fn owns(&self, id: EntityId) -> bool {
        id.owner() == self.owner
    }

    fn slot_state(&self, slot: usize) -> Option<(SlotState, u32)> {
        let entry = self.slots.get(slot)?;
        Some((entry.state, entry.generation))
    }

    #[cfg(test)]
    pub(crate) fn generation_for_slot(&self, slot: usize) -> u32 {
        self.slots.get(slot).map_or(0, |entry| entry.generation)
    }

    #[cfg(test)]
    pub(crate) fn set_generation_for_test(&mut self, id: EntityId, generation: u32) {
        let slot = id.slot() as usize;
        self.slots[slot].generation = generation;
        if self.slots[slot].state == SlotState::Live {
            self.live[slot] = generation;
        }
    }

    #[cfg(test)]
    #[allow(private_interfaces)]
    pub(crate) fn ensure_state_for_test(
        &self,
        slot: usize,
        expected: SlotState,
        generation: u32,
    ) -> Result<(), AllocatorError> {
        self.ensure_state(slot, expected, generation)
    }
}

impl Default for EntityAllocator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
