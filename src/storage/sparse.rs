//! Sparse set with dense iteration and per-value change detection.
//!
//! `entity.slot()` maps through `sparse` into parallel `dense`, `data`, `added`, and `changed`
//! vectors so queries can scan populations without walking empty slots.
//! Membership is slot-only: World validates ownership and generation before direct access,
//! and removes rows before slot reuse. Dense rows may move on any removal.

use alloc::vec::Vec;

use crate::entity::EntityId;
use crate::storage::table::Cells;
use crate::time::ChangeTick;

// The allocator never issues slot u32::MAX. With at most one row per slot,
// the largest possible zero-based dense index is u32::MAX - 1.
const NO_ROW: u32 = u32::MAX;

/// Entity-indexed sparse array with dense iteration and change tracking.
#[allow(dead_code)]
pub(crate) struct SparseSet<T> {
    sparse: Vec<u32>,
    dense: Vec<u32>,
    data: Vec<T>,
    added: Vec<u64>,
    changed: Vec<u64>,
}

/// The values of a [`SparseSet`] by entity slot, for loops over many slots. Unlike the set, its
/// slices can stay in registers. Lookups do not validate an entity's generation.
pub(crate) struct SlotValues<'a, T> {
    sparse: &'a [u32],
    data: &'a [T],
}

impl<'a, T> SlotValues<'a, T> {
    #[inline(always)]
    pub(crate) fn get(&self, slot: u32) -> Option<&'a T> {
        // NO_ROW is past the end of every store, so one bounds check rejects it too.
        self.data.get(*self.sparse.get(slot as usize)? as usize)
    }
}

/// [`SlotValues`] for writing, with the changed ticks.
pub(crate) struct SlotCells<'a, T> {
    sparse: &'a [u32],
    cells: Cells<'a, T>,
}

impl<T> SlotCells<'_, T> {
    /// The value of `slot` and its changed tick, which stays as it is.
    #[inline(always)]
    pub(crate) fn row(&mut self, slot: u32) -> Option<(&mut T, &mut u64)> {
        // NO_ROW is past the end of every store, so one bounds check rejects it too.
        self.cells.row(*self.sparse.get(slot as usize)? as usize)
    }

    /// The value of `slot`, marked changed at `tick`.
    #[inline(always)]
    pub(crate) fn stamp(&mut self, slot: u32, tick: ChangeTick) -> Option<&mut T> {
        let (value, changed) = self.row(slot)?;
        *changed = tick.raw();
        Some(value)
    }
}

/// Dense `(slot, value)` iterator over one [`SparseSet`].
#[allow(dead_code)]
pub(crate) struct SparseIter<'a, T> {
    index: usize,
    set: &'a SparseSet<T>,
}

#[allow(dead_code)]
impl<T> SparseSet<T> {
    pub fn new() -> Self {
        Self {
            sparse: Vec::new(),
            dense: Vec::new(),
            data: Vec::new(),
            added: Vec::new(),
            changed: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.dense.len()
    }

    pub fn dense_slots(&self) -> &[u32] {
        &self.dense
    }

    /// The dense rows: the slot of each, with its value and changed tick.
    pub(crate) fn rows_mut(&mut self) -> (&[u32], Cells<'_, T>) {
        (&self.dense, Cells::new(&mut self.data, &mut self.changed))
    }

    pub(crate) fn by_slot(&self) -> SlotValues<'_, T> {
        let (sparse, data) = (&self.sparse, &self.data);
        SlotValues { sparse, data }
    }

    pub(crate) fn by_slot_mut(&mut self) -> SlotCells<'_, T> {
        SlotCells {
            sparse: &self.sparse,
            cells: Cells::new(&mut self.data, &mut self.changed),
        }
    }

    pub fn dense_slot(&self, index: usize) -> Option<u32> {
        self.dense.get(index).copied()
    }

    pub(crate) fn values(&self) -> &[T] {
        &self.data
    }

    /// Looks up a populated slot without validating its entity generation.
    pub(crate) fn at_slot(&self, slot: u32) -> Option<&T> {
        // NO_ROW is past the end of every store, so one bounds check rejects it too.
        self.data.get(*self.sparse.get(slot as usize)? as usize)
    }

    pub fn dense_index(&self, entity: EntityId) -> Option<usize> {
        let index = *self.sparse.get(entity.slot() as usize)?;
        (index != NO_ROW).then_some(index as usize)
    }

    /// The row of every slot, past the end for absent ones, and the added or changed tick of
    /// every row.
    pub(crate) fn ticks(&self, added: bool) -> (&[u32], &[u64]) {
        let ticks = if added { &self.added } else { &self.changed };
        (&self.sparse, ticks)
    }

    pub fn added_tick(&self, index: usize) -> Option<ChangeTick> {
        self.added.get(index).copied().map(ChangeTick::from_raw)
    }

    pub fn changed_tick(&self, index: usize) -> Option<ChangeTick> {
        self.changed.get(index).copied().map(ChangeTick::from_raw)
    }

    pub fn insert_with_tick(&mut self, entity: EntityId, value: T, tick: ChangeTick) -> Option<T> {
        let slot = entity.slot() as usize;
        if self.sparse.len() <= slot {
            grow_to(&mut self.sparse, slot);
        }
        let raw = tick.raw();
        let row = &mut self.sparse[slot];
        if *row != NO_ROW {
            let dense_idx = *row as usize;
            self.changed[dense_idx] = raw;
            return Some(core::mem::replace(&mut self.data[dense_idx], value));
        }
        let dense_idx = self.dense.len();
        debug_assert!(dense_idx < NO_ROW as usize);
        self.dense.push(entity.slot());
        self.data.push(value);
        self.added.push(raw);
        self.changed.push(raw);
        *row = dense_idx as u32;
        None
    }

    pub fn get(&self, entity: EntityId) -> Option<&T> {
        let dense_idx = self.dense_index(entity)?;
        self.data.get(dense_idx)
    }

    /// Borrows a slot's value and changed tick without stamping it or validating generation.
    pub(crate) fn slot_mut(&mut self, slot: u32) -> Option<(&mut T, &mut u64)> {
        // NO_ROW is past the end of every store, so one bounds check rejects it too.
        let index = *self.sparse.get(slot as usize)? as usize;
        Some((self.data.get_mut(index)?, &mut self.changed[index]))
    }

    pub fn contains_slot(&self, entity: EntityId) -> bool {
        self.dense_index(entity)
            .is_some_and(|dense_idx| dense_idx < self.dense.len())
    }

    /// Detaches a slot's value and repairs dense membership and ticks before returning it.
    /// Dropping the returned value may unwind without leaving the set partly removed.
    pub fn remove(&mut self, entity: EntityId) -> Option<T> {
        let row = self.sparse.get_mut(entity.slot() as usize)?;
        if *row == NO_ROW {
            return None;
        }
        let dense_idx = core::mem::replace(row, NO_ROW) as usize;
        let last_slot = self.dense.pop()?;
        if dense_idx == self.dense.len() {
            self.added.pop();
            self.changed.pop();
            return self.data.pop();
        }
        self.dense[dense_idx] = last_slot;
        self.sparse[last_slot as usize] = dense_idx as u32;
        self.added.swap_remove(dense_idx);
        self.changed.swap_remove(dense_idx);
        Some(self.data.swap_remove(dense_idx))
    }

    pub fn iter(&self) -> SparseIter<'_, T> {
        SparseIter {
            index: 0,
            set: self,
        }
    }
}

/// Slots come one after another, so this adds some more at once. Filling all that is allocated
/// would hold up the frame in which a large index doubles.
#[cold]
#[inline(never)]
fn grow_to(sparse: &mut Vec<u32>, slot: usize) {
    sparse.reserve(slot + 1 - sparse.len());
    sparse.resize(sparse.capacity().min(slot + 64), NO_ROW);
}

impl<'a, T> Iterator for SparseIter<'a, T> {
    type Item = (u32, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.set.dense.len() {
            return None;
        }
        let idx = self.index;
        self.index += 1;
        Some((self.set.dense[idx], self.set.data.get(idx)?))
    }
}

impl<T> Default for SparseSet<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
