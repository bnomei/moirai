//! Sparse set with dense iteration and per-value change detection.
//!
//! `entity.slot()` maps through `sparse` into parallel `dense`, `data`, `added`, and `changed`
//! vectors so queries can scan populations without walking empty slots.

use alloc::vec::Vec;

use crate::entity::EntityId;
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

    pub fn dense_slot(&self, index: usize) -> Option<u32> {
        self.dense.get(index).copied()
    }

    pub fn dense_value(&self, index: usize) -> Option<&T> {
        self.data.get(index)
    }

    pub fn dense_index(&self, entity: EntityId) -> Option<usize> {
        let index = *self.sparse.get(entity.slot() as usize)?;
        (index != NO_ROW).then_some(index as usize)
    }

    pub fn added_tick(&self, index: usize) -> Option<ChangeTick> {
        self.added.get(index).copied().map(ChangeTick::from_raw)
    }

    pub fn changed_tick(&self, index: usize) -> Option<ChangeTick> {
        self.changed.get(index).copied().map(ChangeTick::from_raw)
    }

    pub fn insert_with_tick(&mut self, entity: EntityId, value: T, tick: ChangeTick) -> Option<T> {
        let slot = entity.slot() as usize;
        self.ensure_sparse(slot);
        let raw = tick.raw();
        let index = self.sparse[slot];
        if index != NO_ROW {
            let dense_idx = index as usize;
            self.changed[dense_idx] = raw;
            return Some(core::mem::replace(&mut self.data[dense_idx], value));
        }
        let dense_idx = self.dense.len();
        debug_assert!(dense_idx < NO_ROW as usize);
        self.dense.push(entity.slot());
        self.data.push(value);
        self.added.push(raw);
        self.changed.push(raw);
        self.sparse[slot] = dense_idx as u32;
        None
    }

    pub fn get(&self, entity: EntityId) -> Option<&T> {
        let dense_idx = self.dense_index(entity)?;
        self.data.get(dense_idx)
    }

    pub(crate) fn value_and_changed_mut(&mut self, entity: EntityId) -> Option<(&mut T, &mut u64)> {
        let index = self.dense_index(entity)?;
        Some((self.data.get_mut(index)?, &mut self.changed[index]))
    }

    pub fn get_mut_with_tick(&mut self, entity: EntityId, tick: ChangeTick) -> Option<&mut T> {
        let dense_idx = self.dense_index(entity)?;
        self.changed[dense_idx] = tick.raw();
        self.data.get_mut(dense_idx)
    }

    pub fn contains_slot(&self, entity: EntityId) -> bool {
        self.dense_index(entity)
            .is_some_and(|dense_idx| dense_idx < self.dense.len())
    }

    pub fn remove(&mut self, entity: EntityId) -> Option<T> {
        let slot = entity.slot() as usize;
        let dense_idx = self.dense_index(entity)?;
        let last_idx = self.dense.len() - 1;
        self.sparse[slot] = NO_ROW;

        if dense_idx == last_idx {
            self.dense.pop();
            self.added.pop();
            self.changed.pop();
            return self.data.pop();
        }

        let last_slot = self.dense[last_idx];
        self.dense[dense_idx] = last_slot;
        self.dense.pop();

        let value = self.data.swap_remove(dense_idx);
        let _ = self.added.swap_remove(dense_idx);
        let _ = self.changed.swap_remove(dense_idx);
        self.sparse[last_slot as usize] = dense_idx as u32;
        Some(value)
    }

    pub fn iter(&self) -> SparseIter<'_, T> {
        SparseIter {
            index: 0,
            set: self,
        }
    }

    fn ensure_sparse(&mut self, slot: usize) {
        if self.sparse.len() <= slot {
            self.sparse.resize(slot + 1, NO_ROW);
        }
    }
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
