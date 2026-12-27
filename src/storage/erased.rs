//! Type-erased sparse component storage.
//!
//! [`SparseStore`] dispatches between typed payloads, tag markers, and empty placeholders.
//! [`ErasedSparseStorage`] exposes dense slots and change-detection metadata without `T`.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::any::Any;

use crate::entity::EntityId;
use crate::storage::sparse::{Rows, SlotCells, SlotValues, SparseSet};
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
    /// The rows, and the `Vec<T>` of values for [`put`](crate::storage::put).
    fn parts(&mut self) -> (&mut Rows, &mut dyn Any);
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

    pub(crate) fn by_slot(&self) -> SlotValues<'_, T> {
        self.set.by_slot()
    }

    pub(crate) fn by_slot_mut(&mut self) -> SlotCells<'_, T> {
        self.set.by_slot_mut()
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

    fn parts(&mut self) -> (&mut Rows, &mut dyn Any) {
        let (rows, values) = self.set.parts();
        (rows, values)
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

    fn parts(&mut self) -> (&mut Rows, &mut dyn Any) {
        let (rows, values) = self.set.get_or_insert_with(Box::default).parts();
        (rows, values)
    }
}

/// The sparse stores, including tags, that hold a row for each entity slot, with a bit per store.
/// Every insertion and removal is recorded, so a bit is as good as a look into its store.
///
/// A word covers `usize::BITS` components. Each word has its own column, so that a filter only
/// reads what it tests. A column ends at some point after the last slot with a row.
pub(crate) struct StoreBits(Box<[Vec<usize>]>);

impl StoreBits {
    pub fn new(components: usize) -> Self {
        let words = components.div_ceil(usize::BITS as usize);
        Self((0..words).map(|_| Vec::new()).collect())
    }

    /// The word of a component, and its bit in there.
    #[inline(always)]
    pub fn place(index: usize) -> (usize, usize) {
        let bits = usize::BITS as usize;
        (index / bits, 1 << (index % bits))
    }

    #[inline]
    pub fn insert(&mut self, slot: u32, index: usize) {
        let (word, bit) = Self::place(index);
        let column = &mut self.0[word];
        match column.get_mut(slot as usize) {
            Some(stores) => *stores |= bit,
            None => grow_with(column, slot as usize, bit),
        }
    }

    #[inline]
    pub fn remove(&mut self, slot: u32, index: usize) {
        let (word, bit) = Self::place(index);
        if let Some(stores) = self.0[word].get_mut(slot as usize) {
            *stores &= !bit;
        }
    }

    pub fn contains(&self, slot: u32, index: usize) -> bool {
        let (word, bit) = Self::place(index);
        stores_at(&self.0[word], slot) & bit != 0
    }

    pub fn words(&self) -> usize {
        self.0.len()
    }

    /// The stores of one word that hold a row for `slot`, in ascending order.
    pub fn indices(&self, slot: u32, word: usize) -> impl Iterator<Item = usize> {
        let mut rest = stores_at(&self.0[word], slot);
        core::iter::from_fn(move || {
            let bit = rest.trailing_zeros();
            rest &= rest.wrapping_sub(1);
            (bit < usize::BITS).then_some(word * usize::BITS as usize + bit as usize)
        })
    }
}

#[inline(always)]
fn stores_at(column: &[usize], slot: u32) -> usize {
    column.get(slot as usize).map_or(0, |&stores| stores)
}

#[cold]
#[inline(never)]
fn grow_with(column: &mut Vec<usize>, slot: usize, stores: usize) {
    column.resize(slot + 1, 0);
    column[slot] = stores;
    // The next slots tend to follow, so they take what was allocated.
    column.resize(column.capacity(), 0);
}

/// Sparse stores of one word that a query requires or excludes.
#[derive(Clone, Copy)]
pub(crate) struct StoreTest {
    pub word: usize,
    pub mask: usize,
    pub wanted: usize,
}

impl StoreTest {
    pub const ANY: Self = Self {
        word: 0,
        mask: 0,
        wanted: 0,
    };

    #[inline(always)]
    pub fn is_any(&self) -> bool {
        self.mask == 0
    }

    #[inline(always)]
    pub fn passing(&self, bits: &StoreBits, slots: &[u32]) -> u32 {
        self.bind(bits).passing(slots)
    }

    #[inline(always)]
    pub fn bind(self, bits: &StoreBits) -> StoreFilter<'_> {
        let column = bits.0.get(self.word).map_or(&[][..], |column| column);
        StoreFilter { column, test: self }
    }
}

/// A [`StoreTest`] with the bits that it reads, for one comparison per entity.
#[derive(Clone, Copy)]
pub(crate) struct StoreFilter<'w> {
    column: &'w [usize],
    test: StoreTest,
}

impl StoreFilter<'_> {
    pub const ANY: Self = Self {
        column: &[],
        test: StoreTest::ANY,
    };

    #[inline(always)]
    pub fn is_any(&self) -> bool {
        self.test.is_any()
    }

    pub fn word(&self) -> usize {
        self.test.word
    }

    #[inline(always)]
    pub fn passes(&self, slot: u32) -> bool {
        stores_at(self.column, slot) & self.test.mask == self.test.wanted
    }

    /// Which of up to 32 `slots` pass: bit i stands for `slots[i]`.
    #[inline(always)]
    pub fn passing(&self, slots: &[u32]) -> u32 {
        let last_first = slots.iter().rev();
        last_first.fold(0, |rows, &slot| rows << 1 | u32::from(self.passes(slot)))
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
        *typed.by_slot_mut().stamp(1, tick).expect("mut") = 9;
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
        *typed.by_slot_mut().stamp(6, tick).expect("mut") = 4;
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
