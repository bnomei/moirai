//! Type-erased sparse component storage.
//!
//! [`SparseStore`] dispatches between typed payloads, tag markers, and empty placeholders.
//! [`ErasedSparseStorage`] exposes dense slots and change-detection metadata without `T`.

use alloc::boxed::Box;
use core::any::Any;

use crate::entity::EntityId;
use crate::storage::sparse::SparseSet;
use crate::storage::table::Cells;
use crate::time::ChangeTick;

/// Sparse storage operations visible to the world without monomorphizing over `T`.
#[allow(dead_code)]
pub(crate) trait ErasedSparseStorage {
    fn remove_entity(&mut self, entity: EntityId);
    fn contains_entity(&self, entity: EntityId) -> bool;
    fn len(&self) -> usize;
    fn added_tick(&self, entity: EntityId) -> Option<ChangeTick>;
    fn changed_tick(&self, entity: EntityId) -> Option<ChangeTick>;
    fn dense_slots(&self) -> &[u32];
    /// The dense row of every slot, and the added or changed tick of every dense row.
    fn ticks(&self, added: bool) -> (&[u32], &[u64]);
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

/// Typed sparse component population with per-entity change ticks.
pub(crate) struct TypedSparseStorage<T: 'static> {
    set: SparseSet<T>,
}

#[allow(dead_code)]
impl<T: 'static> TypedSparseStorage<T> {
    pub fn new() -> Self {
        Self {
            set: SparseSet::new(),
        }
    }

    pub fn insert_with_tick(&mut self, entity: EntityId, value: T, tick: ChangeTick) -> Option<T> {
        self.set.insert_with_tick(entity, value, tick)
    }

    pub fn get(&self, entity: EntityId) -> Option<&T> {
        self.set.get(entity)
    }

    pub(crate) fn slot_mut(&mut self, slot: u32) -> Option<(&mut T, &mut u64)> {
        self.set.slot_mut(slot)
    }

    pub(crate) fn rows_mut(&mut self) -> (&[u32], Cells<'_, T>) {
        self.set.rows_mut()
    }

    pub fn get_mut_with_tick(&mut self, entity: EntityId, tick: ChangeTick) -> Option<&mut T> {
        self.set.get_mut_with_tick(entity, tick)
    }

    pub fn remove(&mut self, entity: EntityId) -> Option<T> {
        self.set.remove(entity)
    }

    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub(crate) fn values(&self) -> &[T] {
        self.set.values()
    }

    pub(crate) fn at_slot(&self, slot: u32) -> Option<&T> {
        self.set.at_slot(slot)
    }

    pub fn added_tick(&self, entity: EntityId) -> Option<ChangeTick> {
        let dense_idx = self.set.dense_index(entity)?;
        self.set.added_tick(dense_idx)
    }

    pub fn changed_tick(&self, entity: EntityId) -> Option<ChangeTick> {
        let dense_idx = self.set.dense_index(entity)?;
        self.set.changed_tick(dense_idx)
    }
}

impl<T: 'static> ErasedSparseStorage for TypedSparseStorage<T> {
    fn remove_entity(&mut self, entity: EntityId) {
        let _ = self.set.remove(entity);
    }

    fn contains_entity(&self, entity: EntityId) -> bool {
        self.set.contains_slot(entity)
    }

    fn len(&self) -> usize {
        self.set.len()
    }

    fn added_tick(&self, entity: EntityId) -> Option<ChangeTick> {
        TypedSparseStorage::added_tick(self, entity)
    }

    fn changed_tick(&self, entity: EntityId) -> Option<ChangeTick> {
        TypedSparseStorage::changed_tick(self, entity)
    }

    fn dense_slots(&self) -> &[u32] {
        self.set.dense_slots()
    }

    fn ticks(&self, added: bool) -> (&[u32], &[u64]) {
        self.set.ticks(added)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Sparse tag-marker storage backed by unit payloads in a [`SparseSet`].
#[allow(dead_code)]
pub(crate) struct TagSparseStorage {
    // None means registered but never populated. Retain the set after the last removal.
    set: Option<Box<SparseSet<()>>>,
}

#[allow(dead_code)]
impl TagSparseStorage {
    pub fn new() -> Self {
        Self { set: None }
    }

    pub fn insert_with_tick(&mut self, entity: EntityId, tick: ChangeTick) -> bool {
        self.set
            .get_or_insert_with(Box::default)
            .insert_with_tick(entity, (), tick)
            .is_none()
    }

    pub fn contains(&self, entity: EntityId) -> bool {
        self.set
            .as_ref()
            .is_some_and(|set| set.contains_slot(entity))
    }

    pub fn remove(&mut self, entity: EntityId) -> bool {
        self.set
            .as_mut()
            .is_some_and(|set| set.remove(entity).is_some())
    }

    pub fn len(&self) -> usize {
        self.set.as_deref().map_or(0, SparseSet::len)
    }

    pub fn added_tick(&self, entity: EntityId) -> Option<ChangeTick> {
        let set = self.set.as_deref()?;
        set.added_tick(set.dense_index(entity)?)
    }

    pub fn changed_tick(&self, entity: EntityId) -> Option<ChangeTick> {
        let set = self.set.as_deref()?;
        set.changed_tick(set.dense_index(entity)?)
    }

    pub fn dense_slots(&self) -> &[u32] {
        self.set.as_deref().map_or(&[], SparseSet::dense_slots)
    }
}

impl ErasedSparseStorage for TagSparseStorage {
    fn remove_entity(&mut self, entity: EntityId) {
        self.remove(entity);
    }

    fn contains_entity(&self, entity: EntityId) -> bool {
        self.contains(entity)
    }

    fn len(&self) -> usize {
        TagSparseStorage::len(self)
    }

    fn added_tick(&self, entity: EntityId) -> Option<ChangeTick> {
        TagSparseStorage::added_tick(self, entity)
    }

    fn changed_tick(&self, entity: EntityId) -> Option<ChangeTick> {
        TagSparseStorage::changed_tick(self, entity)
    }

    fn dense_slots(&self) -> &[u32] {
        TagSparseStorage::dense_slots(self)
    }

    fn ticks(&self, added: bool) -> (&[u32], &[u64]) {
        self.set
            .as_deref()
            .map_or((&[], &[]), |set| set.ticks(added))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Sparse stores, including tags, that hold a row for one entity slot.
/// Low indices have individual bits, which match store membership exactly: every insertion and
/// removal is recorded. All indices at or above the final bit share that bit, which stays set
/// until the slot is recycled and names stores that may hold a row.
#[derive(Clone, Copy)]
pub(crate) struct StoreSet(usize);

impl StoreSet {
    pub const EMPTY: Self = Self(0);
    pub const SHARED: usize = usize::BITS as usize - 1;

    pub fn insert(&mut self, index: usize) {
        self.0 |= 1 << index.min(Self::SHARED);
    }

    /// Adds a store and returns whether it was absent for certain.
    pub fn insert_absent(&mut self, index: usize) -> bool {
        let before = self.0;
        self.insert(index);
        self.0 != before
    }

    /// Records a removal. The shared bit stays, as other stores may rely on it.
    pub fn remove(&mut self, index: usize) {
        if index < Self::SHARED {
            self.0 &= !(1 << index);
        }
    }

    /// Candidate indices below the store count `len`, in ascending order, without duplicates.
    pub fn indices(self, len: usize) -> impl Iterator<Item = usize> {
        let (mut rest, mut shared) = (self.0, Self::SHARED);
        core::iter::from_fn(move || {
            let index = rest.trailing_zeros() as usize;
            if index < Self::SHARED {
                rest &= rest - 1;
                return Some(index);
            }
            // Only the shared bit can be left. It names every index from its own on.
            let index = shared;
            shared += 1;
            (rest != 0 && index < len).then_some(index)
        })
    }
}

/// Sparse membership that a query requires or excludes, tested with one comparison per entity.
#[derive(Clone, Copy)]
pub(crate) struct StoreFilter {
    mask: usize,
    wanted: usize,
}

impl StoreFilter {
    pub const ANY: Self = Self { mask: 0, wanted: 0 };

    /// Adds one store. Returns `false` when it has no bit of its own to test.
    pub fn add(&mut self, index: usize, wanted: bool) -> bool {
        if index >= StoreSet::SHARED {
            return false;
        }
        self.mask |= 1 << index;
        self.wanted |= usize::from(wanted) << index;
        true
    }

    #[inline(always)]
    pub fn is_any(&self) -> bool {
        self.mask == 0
    }

    #[inline(always)]
    pub fn passes(self, stores: StoreSet) -> bool {
        stores.0 & self.mask == self.wanted
    }
}

/// Registry-selected sparse storage variant for one component index.
pub(crate) enum SparseStore {
    /// Zero-sized tag marker population.
    Tag(TagSparseStorage),
    /// Typed or dynamically erased payload storage.
    Erased(Box<dyn ErasedSparseStorage>),
    /// Inert placeholder for unregistered or unused indices.
    Empty,
}

#[allow(dead_code)]
impl SparseStore {
    pub fn new_tag() -> Self {
        Self::Tag(TagSparseStorage::new())
    }

    pub fn new_typed<T: 'static>() -> Self {
        Self::Erased(Box::new(TypedSparseStorage::<T>::new()))
    }

    pub fn new_empty() -> Self {
        Self::Empty
    }

    pub fn contains_entity(&self, entity: EntityId) -> bool {
        match self {
            Self::Tag(store) => store.contains(entity),
            Self::Erased(store) => store.contains_entity(entity),
            Self::Empty => false,
        }
    }

    pub fn remove_entity(&mut self, entity: EntityId) {
        match self {
            Self::Tag(store) => store.remove_entity(entity),
            Self::Erased(store) => store.remove_entity(entity),
            Self::Empty => {}
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Tag(store) => store.len(),
            Self::Erased(store) => store.len(),
            Self::Empty => 0,
        }
    }

    pub fn typed_mut<T: 'static>(&mut self) -> Option<&mut TypedSparseStorage<T>> {
        match self {
            Self::Erased(store) => store.as_any_mut().downcast_mut(),
            _ => None,
        }
    }

    pub fn typed<T: 'static>(&self) -> Option<&TypedSparseStorage<T>> {
        match self {
            Self::Erased(store) => store.as_any().downcast_ref(),
            _ => None,
        }
    }

    pub fn tag(&self) -> Option<&TagSparseStorage> {
        match self {
            Self::Tag(store) => Some(store),
            _ => None,
        }
    }

    pub fn tag_mut(&mut self) -> Option<&mut TagSparseStorage> {
        match self {
            Self::Tag(store) => Some(store),
            _ => None,
        }
    }

    pub(crate) fn as_erased_mut(&mut self) -> Option<&mut dyn ErasedSparseStorage> {
        match self {
            Self::Erased(store) => Some(store.as_mut()),
            _ => None,
        }
    }

    pub(crate) fn sparse_added_tick(&self, entity: EntityId) -> Option<ChangeTick> {
        match self {
            Self::Tag(store) => store.added_tick(entity),
            Self::Erased(store) => store.added_tick(entity),
            Self::Empty => None,
        }
    }

    pub(crate) fn sparse_changed_tick(&self, entity: EntityId) -> Option<ChangeTick> {
        match self {
            Self::Tag(store) => store.changed_tick(entity),
            Self::Erased(store) => store.changed_tick(entity),
            Self::Empty => None,
        }
    }

    pub(crate) fn dense_slots(&self) -> &[u32] {
        match self {
            Self::Tag(store) => store.dense_slots(),
            Self::Erased(store) => store.dense_slots(),
            Self::Empty => &[],
        }
    }

    pub(crate) fn ticks(&self, added: bool) -> (&[u32], &[u64]) {
        match self {
            Self::Tag(store) => store.ticks(added),
            Self::Erased(store) => store.ticks(added),
            Self::Empty => (&[], &[]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entity::EntityId;
    use crate::time::ChangeTick;

    fn entity(slot: u32) -> EntityId {
        EntityId::from_parts(slot, 1)
    }

    #[test]
    fn typed_sparse_erased_trait_round_trip() {
        let mut store = SparseStore::new_typed::<i32>();
        let tick = ChangeTick::from_raw(1);
        let typed = store.typed_mut::<i32>().expect("typed");
        typed.insert_with_tick(entity(1), 7, tick);
        *typed.get_mut_with_tick(entity(1), tick).expect("mut") = 9;
        assert_eq!(typed.values().first(), Some(&9));
        assert_eq!(store.sparse_added_tick(entity(1)), Some(tick));
        assert_eq!(store.sparse_changed_tick(entity(1)), Some(tick));
        store.remove_entity(entity(1));
        assert_eq!(store.len(), 0);
    }

    #[test]
    fn tag_sparse_store_tracks_membership_and_ticks() {
        let mut store = SparseStore::new_tag();
        let tick = ChangeTick::from_raw(2);
        let tag = store.tag_mut().expect("tag");
        assert!(tag.insert_with_tick(entity(4), tick));
        assert!(store.contains_entity(entity(4)));
        assert_eq!(store.sparse_added_tick(entity(4)), Some(tick));
        store.remove_entity(entity(4));
        assert!(!store.contains_entity(entity(4)));
    }

    #[test]
    fn empty_sparse_store_is_inert() {
        let mut store = SparseStore::new_empty();
        assert_eq!(store.len(), 0);
        assert!(!store.contains_entity(entity(0)));
        assert!(store.dense_slots().is_empty());
        store.remove_entity(entity(0));
        assert!(store.typed::<i32>().is_none());
        assert!(store.tag().is_none());
        assert!(store.as_erased_mut().is_none());
        assert!(store.sparse_added_tick(entity(0)).is_none());
        assert!(store.sparse_changed_tick(entity(0)).is_none());
        assert_eq!(store.ticks(false), (&[][..], &[][..]));
    }

    #[test]
    fn tag_sparse_storage_implements_erased_trait() {
        let mut tag = TagSparseStorage::new();
        let tick = ChangeTick::from_raw(4);
        assert!(tag.insert_with_tick(entity(5), tick));
        let erased: &mut dyn ErasedSparseStorage = &mut tag;
        assert!(erased.contains_entity(entity(5)));
        assert_eq!(erased.len(), 1);
        assert_eq!(erased.added_tick(entity(5)), Some(tick));
        assert_eq!(erased.changed_tick(entity(5)), Some(tick));
        assert_eq!(erased.dense_slots(), &[5]);
        assert!(erased.as_any().is::<TagSparseStorage>());
        erased.remove_entity(entity(5));
        assert_eq!(erased.len(), 0);
    }

    #[test]
    fn typed_store_exposes_erased_mut_and_changed_tick() {
        let mut store = SparseStore::new_typed::<i32>();
        let tick = ChangeTick::from_raw(5);
        let erased = store.as_erased_mut().expect("erased");
        assert_eq!(erased.len(), 0);
        let typed = store.typed_mut::<i32>().expect("typed");
        typed.insert_with_tick(entity(6), 3, tick);
        *typed.get_mut_with_tick(entity(6), tick).expect("mut") = 4;
        assert_eq!(store.sparse_changed_tick(entity(6)), Some(tick));
    }

    #[test]
    fn tag_sparse_changed_tick_is_exposed_through_store_facade() {
        let mut store = SparseStore::new_tag();
        let tick = ChangeTick::from_raw(6);
        let tag = store.tag_mut().expect("tag");
        assert!(tag.insert_with_tick(entity(7), tick));
        assert_eq!(store.sparse_changed_tick(entity(7)), Some(tick));
    }

    #[test]
    fn typed_store_tag_mut_returns_none() {
        let mut store = SparseStore::new_typed::<i32>();
        assert!(store.tag_mut().is_none());
    }

    #[test]
    fn tag_sparse_as_any_mut_round_trip() {
        let mut tag = TagSparseStorage::new();
        let erased: &mut dyn ErasedSparseStorage = &mut tag;
        assert!(erased.as_any_mut().is::<TagSparseStorage>());
    }

    #[test]
    fn tag_sparse_erased_trait_and_store_facade() {
        let mut store = SparseStore::new_tag();
        let tick = ChangeTick::from_raw(3);
        {
            let tag = store.tag_mut().expect("tag");
            assert!(tag.insert_with_tick(entity(2), tick));
            assert_eq!(tag.len(), 1);
            assert_eq!(tag.added_tick(entity(2)), Some(tick));
            assert_eq!(tag.changed_tick(entity(2)), Some(tick));
            assert_eq!(tag.dense_slots(), &[2]);
        }
        assert!(store.as_erased_mut().is_none());
        assert_eq!(store.dense_slots(), &[2]);
        assert_eq!(store.ticks(true).1, &[tick.raw()]);
        store.remove_entity(entity(2));
        assert_eq!(store.len(), 0);
        assert!(!store.tag().expect("tag view").contains(entity(2)));
    }
}
