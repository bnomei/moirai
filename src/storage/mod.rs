//! Component storage engines: sparse sets and archetype tables.
//!
//! Sparse values and tags keep independent dense populations; table components share
//! signature-grouped archetype rows. Both track membership by entity slot, leaving handle
//! validation and slot-reuse ordering to World. Erased facades support registry-driven
//! access and relocation, while [`Cells`] exposes row-aligned values and changed ticks.

mod archetype;
mod erased;
mod sparse;
mod table;

pub(crate) use archetype::{table_column_factory, ArchetypeStorage, TableColumnFactory};
pub(crate) use erased::{
    ErasedSparseStorage, SparseStore, StoreBits, StoreFilter, StoreTest, TagSparseStorage,
    TypedSparseStorage,
};
pub(crate) use sparse::SlotCells;
pub(crate) use table::{put, Cells, ErasedTableColumn};
