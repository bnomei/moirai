//! Sparse set with dense iteration and per-value change detection.
//!
//! `entity.slot()` maps through `sparse` into parallel `dense`, `data`, `added`, and `changed`
//! vectors so queries can scan populations without walking empty slots.
//! Membership is slot-only: World validates ownership and generation before direct access,
//! and removes rows before slot reuse. Dense rows may move on any removal.

use alloc::vec::Vec;

use crate::entity::EntityId;
use crate::storage::table::{Cells, Ticks};
use crate::time::ChangeTick;

// The allocator never issues slot u32::MAX. With at most one row per slot,
// the largest possible zero-based dense index is u32::MAX - 1.
const NO_ROW: u32 = u32::MAX;

/// Entity-indexed sparse array with dense iteration and change tracking.
#[allow(dead_code)]
pub(crate) struct SparseSet<T> {
    rows: Rows,
    data: Vec<T>,
}

/// Everything about the rows of a [`SparseSet`] but their values. One copy of the machine code
/// serves the sets of all component types.
pub(crate) struct Rows {
    sparse: Vec<u32>,
    dense: Vec<u32>,
    ticks: Ticks,
}

impl Rows {
    /// The row of `slot`, marked changed at `tick`. A new row is past the end of the values, for
    /// the caller to fill.
    pub(crate) fn admit(&mut self, slot: u32, tick: ChangeTick) -> usize {
        let row = match self.sparse.get_mut(slot as usize) {
            Some(row) => row,
            None => grow_to(&mut self.sparse, slot as usize, NO_ROW),
        };
        if *row != NO_ROW {
            self.ticks.changed[*row as usize] = tick.raw();
            return *row as usize;
        }
        let new = self.dense.len();
        debug_assert!(new < NO_ROW as usize);
        *row = new as u32;
        self.dense.push(slot);
        self.ticks.added.push(tick.raw());
        self.ticks.changed.push(tick.raw());
        new
    }

    /// Gives up the row of `slot`. The last row takes its place, as in [`Vec::swap_remove`].
    #[inline(never)]
    fn remove(&mut self, slot: u32) -> Option<usize> {
        let row = self.sparse.get_mut(slot as usize)?;
        if *row == NO_ROW {
            return None;
        }
        let row = core::mem::replace(row, NO_ROW) as usize;
        let last_slot = self.dense.pop()?;
        if let Some(moved) = self.dense.get_mut(row) {
            *moved = last_slot;
            self.sparse[last_slot as usize] = row as u32;
        }
        self.ticks.added.swap_remove(row);
        self.ticks.changed.swap_remove(row);
        Some(row)
    }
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
            rows: Rows {
                sparse: Vec::new(),
                dense: Vec::new(),
                ticks: Ticks::default(),
            },
            data: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.rows.dense.len()
    }

    pub fn dense_slots(&self) -> &[u32] {
        &self.rows.dense
    }

    /// The dense rows: the slot of each, with its value and changed tick.
    pub(crate) fn rows_mut(&mut self) -> (&[u32], Cells<'_, T>) {
        let changed = &mut self.rows.ticks.changed;
        (&self.rows.dense, Cells::new(&mut self.data, changed))
    }

    pub(crate) fn by_slot(&self) -> SlotValues<'_, T> {
        let (sparse, data) = (&self.rows.sparse, &self.data);
        SlotValues { sparse, data }
    }

    pub(crate) fn by_slot_mut(&mut self) -> SlotCells<'_, T> {
        SlotCells {
            sparse: &self.rows.sparse,
            cells: Cells::new(&mut self.data, &mut self.rows.ticks.changed),
        }
    }

    pub fn dense_slot(&self, index: usize) -> Option<u32> {
        self.rows.dense.get(index).copied()
    }

    /// The rows, and the values for [`put`].
    pub(crate) fn parts(&mut self) -> (&mut Rows, &mut Vec<T>) {
        (&mut self.rows, &mut self.data)
    }

    pub(crate) fn values(&self) -> &[T] {
        &self.data
    }

    /// Looks up a populated slot without validating its entity generation.
    pub(crate) fn at_slot(&self, slot: u32) -> Option<&T> {
        // NO_ROW is past the end of every store, so one bounds check rejects it too.
        self.data
            .get(*self.rows.sparse.get(slot as usize)? as usize)
    }

    pub fn dense_index(&self, entity: EntityId) -> Option<usize> {
        let index = *self.rows.sparse.get(entity.slot() as usize)?;
        (index != NO_ROW).then_some(index as usize)
    }

    /// The row of every slot, past the end for absent ones, and the added or changed tick of
    /// every row.
    pub(crate) fn ticks(&self, added: bool) -> (&[u32], &[u64]) {
        (&self.rows.sparse, self.rows.ticks.of(added))
    }

    pub fn added_tick(&self, index: usize) -> Option<ChangeTick> {
        self.rows
            .ticks
            .added
            .get(index)
            .copied()
            .map(ChangeTick::from_raw)
    }

    pub fn changed_tick(&self, index: usize) -> Option<ChangeTick> {
        self.rows
            .ticks
            .changed
            .get(index)
            .copied()
            .map(ChangeTick::from_raw)
    }

    pub fn insert_with_tick(&mut self, entity: EntityId, value: T, tick: ChangeTick) -> Option<T> {
        let row = self.rows.admit(entity.slot(), tick);
        if let Some(stored) = self.data.get_mut(row) {
            return Some(core::mem::replace(stored, value));
        }
        self.data.push(value);
        None
    }

    pub fn get(&self, entity: EntityId) -> Option<&T> {
        let dense_idx = self.dense_index(entity)?;
        self.data.get(dense_idx)
    }

    /// Borrows a slot's value and changed tick without stamping it or validating generation.
    pub(crate) fn slot_mut(&mut self, slot: u32) -> Option<(&mut T, &mut u64)> {
        // NO_ROW is past the end of every store, so one bounds check rejects it too.
        let index = *self.rows.sparse.get(slot as usize)? as usize;
        let changed = &mut self.rows.ticks.changed;
        Some((self.data.get_mut(index)?, &mut changed[index]))
    }

    pub fn contains_slot(&self, entity: EntityId) -> bool {
        self.dense_index(entity)
            .is_some_and(|dense_idx| dense_idx < self.rows.dense.len())
    }

    /// Detaches a slot's value and repairs dense membership and ticks before returning it.
    /// Dropping the returned value may unwind without leaving the set partly removed.
    pub fn remove(&mut self, entity: EntityId) -> Option<T> {
        let row = self.rows.remove(entity.slot())?;
        Some(self.data.swap_remove(row))
    }

    pub fn iter(&self) -> SparseIter<'_, T> {
        SparseIter {
            index: 0,
            set: self,
        }
    }
}

/// Extends a column that has one entry per entity slot. Slots come one after another, so this adds
/// some more at once. Filling all that is allocated would hold up the frame in which a large column
/// doubles.
#[cold]
#[inline(never)]
pub(crate) fn grow_to<T: Copy>(column: &mut Vec<T>, slot: usize, empty: T) -> &mut T {
    column.reserve(slot + 1 - column.len());
    column.resize(column.capacity().min(slot + 64), empty);
    &mut column[slot]
}

impl<'a, T> Iterator for SparseIter<'a, T> {
    type Item = (u32, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.set.rows.dense.len() {
            return None;
        }
        let idx = self.index;
        self.index += 1;
        Some((self.set.rows.dense[idx], self.set.data.get(idx)?))
    }
}

impl<T> Default for SparseSet<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
