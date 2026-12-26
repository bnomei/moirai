//! Archetype-grouped table storage with entity migration.
//!
//! Entities sharing the same table-component signature live in one archetype row set.
//! Inserts and removals relocate rows between archetypes while preserving change ticks.
//! Locations and rows use entity slots, not generations; World validates handles and removes
//! rows before recycling slots. Entities without table components have no archetype location.

use crate::component::{ComponentId, ComponentRegistry, StorageKind};
use crate::entity::EntityId;
use crate::storage::table::{Cells, ErasedTableColumn, TypedTableColumn};
use crate::time::ChangeTick;
use crate::world::query::plan::Term;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::any::{Any, TypeId};
use core::num::NonZeroU32;

pub(crate) type TableColumnFactory = fn() -> Box<dyn ErasedTableColumn>;

const WORD_BITS: usize = usize::BITS as usize;
const ALIGNED: &str = "table columns and entity slots stay aligned";

/// Preserves partial change stamping when a widened query names the wrong column type.
/// Physical column order determines which mutable columns are stamped before the first type
/// mismatch stops acquisition. `wanted` contains column positions, requested types, and stamps.
#[cold]
fn stamp_unbound_row(
    columns: &mut [Box<dyn ErasedTableColumn>],
    wanted: &mut [(usize, TypeId, bool)],
    row: usize,
    tick: ChangeTick,
) {
    wanted.sort_unstable_by_key(|&(at, ..)| at);
    for &mut (at, type_id, stamp) in wanted {
        let column = &mut *columns[at];
        if stamp {
            column.mark_changed(row, tick);
        }
        if ErasedTableColumn::type_id(column) != type_id {
            break;
        }
    }
}

#[inline]
fn two_columns(
    columns: &mut [Box<dyn ErasedTableColumn>],
    a: usize,
    b: usize,
) -> (&mut dyn ErasedTableColumn, &mut dyn ErasedTableColumn) {
    let (low, high) = columns.split_at_mut(a.max(b));
    if a < b {
        (&mut *low[a], &mut *high[0])
    } else {
        (&mut *high[0], &mut *low[b])
    }
}

/// Exclusive row-aligned view of one archetype for in-place query visitation.
/// Column access requires present indices with matching types; a pair must use distinct indices.
/// Table-term filtering does not validate types or sparse membership; callers check those.
pub(crate) struct Table<'a> {
    pub slots: &'a [u32],
    signature: &'a Signature,
    columns: &'a mut [Box<dyn ErasedTableColumn>],
}

impl<'a> Table<'a> {
    pub(crate) fn column<T: 'static>(self, index: usize) -> Cells<'a, T> {
        let at = self.signature.position(index as u32).expect(ALIGNED);
        bind(&mut *self.columns[at]).expect(ALIGNED)
    }

    pub(crate) fn column_pair<A: 'static, B: 'static>(
        self,
        index_a: usize,
        index_b: usize,
    ) -> (Cells<'a, A>, Cells<'a, B>) {
        let at = |index| self.signature.position(index as u32).expect(ALIGNED);
        let (a, b) = two_columns(self.columns, at(index_a), at(index_b));
        (bind(a).expect(ALIGNED), bind(b).expect(ALIGNED))
    }
}

fn bind<T: 'static>(column: &mut dyn ErasedTableColumn) -> Option<Cells<'_, T>> {
    let column = column.as_any_mut().downcast_mut::<TypedTableColumn<T>>()?;
    Some(column.cells())
}

/// Sorted set of table component indices that identifies one archetype.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Signature {
    components: Vec<u32>,
}

impl Signature {
    fn empty() -> Self {
        Self {
            components: Vec::new(),
        }
    }

    fn contains(&self, component_index: u32) -> bool {
        self.components.binary_search(&component_index).is_ok()
    }

    fn satisfies(&self, terms: &[Term]) -> bool {
        terms
            .iter()
            .all(|term| !term.table || self.contains(term.index) == term.wanted)
    }

    fn position(&self, component_index: u32) -> Option<usize> {
        if self.components.len() <= 16 {
            self.components.iter().position(|&i| i == component_index)
        } else {
            self.components.binary_search(&component_index).ok()
        }
    }

    /// Whether this signature is `smaller` plus `component_index`, which `smaller` lacks.
    fn adds(&self, smaller: &Self, component_index: u32) -> bool {
        let (larger, smaller) = (&self.components, &smaller.components);
        let at = smaller.partition_point(|&index| index < component_index);
        larger.len() == smaller.len() + 1
            && larger[at] == component_index
            && larger[..at] == smaller[..at]
            && larger[at + 1..] == smaller[at..]
    }

    fn with_added(mut self, component_index: u32) -> Self {
        if let Err(insert_at) = self.components.binary_search(&component_index) {
            self.components.insert(insert_at, component_index);
        }
        self
    }

    fn with_removed(mut self, component_index: u32) -> Self {
        if let Ok(remove_at) = self.components.binary_search(&component_index) {
            self.components.remove(remove_at);
        }
        self
    }
}

/// Row coordinates for one entity inside an archetype table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Location {
    archetype: u32,
    row_one: NonZeroU32,
}

impl Location {
    fn from_appended_len(archetype: u32, len: usize) -> Self {
        // The allocator issues at most u32::MAX distinct slots, one entry per entity.
        let row_one = u32::try_from(len)
            .ok()
            .and_then(NonZeroU32::new)
            .expect("nonempty table within entity slot limit");
        Self { archetype, row_one }
    }

    fn row(self) -> u32 {
        self.row_one.get() - 1
    }
}

/// Finishes removing a row from all columns if a component destructor unwinds.
/// The iterator advances before each removal, and each column detaches its value and ticks
/// before dropping it. Drop therefore resumes at the next column; a second panic aborts.
struct RowRemoval<'a> {
    columns: core::slice::IterMut<'a, Box<dyn ErasedTableColumn>>,
    row: usize,
}

impl RowRemoval<'_> {
    // Only typed removal supplies an output, and then the table has a single column.
    fn run(&mut self, mut output: Option<&mut dyn Any>) {
        for column in self.columns.by_ref() {
            column.remove_row(self.row, output.take());
        }
    }
}

impl Drop for RowRemoval<'_> {
    fn drop(&mut self) {
        self.run(None);
    }
}

/// Both directions of the last component migration. Archetype IDs are append-only;
/// `None` denotes the empty signature, which has no table.
#[derive(Clone, Copy)]
struct Transition {
    component: u32,
    without: Option<u32>,
    with: u32,
}

/// Table-backed component storage keyed by archetype signature and entity slot.
pub(crate) struct ArchetypeStorage {
    column_factories: Vec<Option<TableColumnFactory>>,
    signatures: Vec<Signature>,
    columns: Vec<Vec<Box<dyn ErasedTableColumn>>>,
    entity_slots: Vec<Vec<u32>>,
    // Bit i is set exactly while entity_slots[i] is nonempty. Shared by every driver.
    occupied: Vec<usize>,
    locations: Vec<Option<Location>>,
    last_transition: Option<Transition>,
}

impl ArchetypeStorage {
    pub fn new(column_factories: Vec<Option<TableColumnFactory>>) -> Self {
        Self {
            column_factories,
            signatures: Vec::new(),
            columns: Vec::new(),
            entity_slots: Vec::new(),
            occupied: Vec::new(),
            locations: Vec::new(),
            last_transition: None,
        }
    }

    pub fn insert_table<T: 'static>(
        &mut self,
        entity: EntityId,
        component_index: u32,
        value: T,
        tick: ChangeTick,
    ) -> Option<T> {
        let location = self.location(entity);
        let source = location.map(|loc| loc.archetype);
        let dest = self.add_destination(source, component_index);
        let archetype = dest as usize;
        if let Some(location) = location.filter(|loc| loc.archetype == dest) {
            return self.write_table_value(
                archetype,
                component_index,
                location.row() as usize,
                value,
                tick,
            );
        }

        let row = self.place_entity(entity, Some(dest)) as usize;
        let _ = self.write_table_value(archetype, component_index, row, value, tick);
        None
    }

    fn write_table_value<T: 'static>(
        &mut self,
        archetype: usize,
        component_index: u32,
        row: usize,
        value: T,
        tick: ChangeTick,
    ) -> Option<T> {
        let column = self.column_position(archetype, component_index);
        self.columns[archetype][column]
            .as_any_mut()
            .downcast_mut::<TypedTableColumn<T>>()
            .expect("table column type mismatch")
            .replace_value(row, value, tick)
    }

    pub fn get_table<T: 'static>(&self, entity: EntityId, component_index: u32) -> Option<&T> {
        let location = self.location(entity)?;
        let archetype = location.archetype as usize;
        let column = self.signatures[archetype].position(component_index)?;
        let row = location.row() as usize;
        self.columns[archetype][column]
            .get_value(row)?
            .downcast_ref::<T>()
    }

    pub(crate) fn table_values<T: 'static>(&self, archetype: usize, index: u32) -> Option<&[T]> {
        let column = self.signatures[archetype].position(index)?;
        Some(
            self.columns[archetype][column]
                .as_any()
                .downcast_ref::<TypedTableColumn<T>>()?
                .values(),
        )
    }

    pub(crate) fn table_value_and_changed_mut<T: 'static>(
        &mut self,
        entity: EntityId,
        component_index: u32,
    ) -> Option<(&mut T, &mut u64)> {
        let location = self.location(entity)?;
        let archetype = location.archetype as usize;
        let column = self.signatures[archetype].position(component_index)?;
        self.columns[archetype][column]
            .as_any_mut()
            .downcast_mut::<TypedTableColumn<T>>()?
            .value_and_changed_mut(location.row() as usize)
    }

    /// Visits `rows` with two distinct columns of the same entity, resolving both typed columns
    /// once per run of rows from the same archetype. Only a `STAMP_B` visit marks B changed.
    #[inline(never)]
    pub(crate) fn visit_pairs<const STAMP_B: bool, A: 'static, B: 'static, E>(
        &mut self,
        (index_a, index_b): (u32, u32),
        rows: impl Iterator<Item = (EntityId, ChangeTick)>,
        missing: impl Fn(EntityId) -> E,
        mut visit: impl FnMut(EntityId, &mut A, &mut B) -> Result<(), E>,
    ) -> Result<(), E> {
        let locations = &self.locations;
        let mut rows = rows.map(|(entity, tick)| {
            let location = locations.get(entity.slot() as usize).copied().flatten();
            (entity, tick, location)
        });
        let mut pending = rows.next();
        while let Some((mut entity, mut tick, location)) = pending {
            let mut location = location.ok_or_else(|| missing(entity))?;
            let archetype = location.archetype;
            let signature = &self.signatures[archetype as usize];
            let col_a = signature.position(index_a).ok_or_else(|| missing(entity))?;
            let col_b = signature.position(index_b).ok_or_else(|| missing(entity))?;
            if col_a == col_b {
                return Err(missing(entity));
            }
            let (a, b) = two_columns(&mut self.columns[archetype as usize], col_a, col_b);
            let (Some(mut a), Some(mut b)) = (bind::<A>(a), bind::<B>(b)) else {
                stamp_unbound_row(
                    &mut self.columns[archetype as usize],
                    &mut [
                        (col_a, TypeId::of::<A>(), true),
                        (col_b, TypeId::of::<B>(), STAMP_B),
                    ],
                    location.row() as usize,
                    tick,
                );
                return Err(missing(entity));
            };
            // Ask for the next row, and so issue its tick, only after a successful visit.
            loop {
                let row = location.row() as usize;
                let a = a.stamp(row, tick).expect(ALIGNED);
                let b = if STAMP_B {
                    b.stamp(row, tick)
                } else {
                    b.get(row)
                };
                visit(entity, a, b.expect(ALIGNED))?;
                pending = rows.next();
                match pending {
                    Some((next, next_tick, Some(at))) if at.archetype == archetype => {
                        (entity, tick, location) = (next, next_tick, at);
                    }
                    _ => break,
                }
            }
        }
        Ok(())
    }

    /// Visits the rows of another driver whose entity also has `component_index`, resolving the
    /// typed column once per run of rows from the same archetype. The caller checked its type.
    #[inline(always)]
    pub(crate) fn visit_slots<X, T: 'static, E>(
        &mut self,
        component_index: usize,
        slots: &[u32],
        rows: Cells<'_, X>,
        mut visit: impl FnMut(u32, (&mut X, &mut u64), (&mut T, &mut u64)) -> Result<(), E>,
    ) -> Result<(), E> {
        let locations = &self.locations;
        let mut rows = slots.iter().zip(rows.rows()).filter_map(|(&slot, row)| {
            let location = locations.get(slot as usize).copied().flatten()?;
            Some((slot, row, location))
        });
        let mut pending = rows.next();
        while let Some((mut slot, mut row, mut location)) = pending {
            let archetype = location.archetype;
            let at = self.signatures[archetype as usize].position(component_index as u32);
            let mut cells =
                at.map(|at| bind::<T>(&mut *self.columns[archetype as usize][at]).expect(ALIGNED));
            loop {
                if let Some(cells) = &mut cells {
                    visit(
                        slot,
                        row,
                        cells.row(location.row() as usize).expect(ALIGNED),
                    )?;
                }
                pending = rows.next();
                match pending {
                    Some((next, beside, at)) if at.archetype == archetype => {
                        (slot, row, location) = (next, beside, at);
                    }
                    _ => break,
                }
            }
        }
        Ok(())
    }

    /// Visits `rows` with their value in one column, resolving the typed column once per run of
    /// rows from the same archetype. Only a `STAMP` visit marks the values changed. A row without
    /// the column gets `None` and ends the visit, so the caller decides which missing storage it
    /// reports first.
    #[inline(always)]
    pub(crate) fn visit_cells<const STAMP: bool, T: 'static, E>(
        &mut self,
        component_index: u32,
        rows: impl Iterator<Item = (EntityId, ChangeTick)>,
        mut visit: impl FnMut(EntityId, ChangeTick, Option<&mut T>) -> Result<(), E>,
    ) -> Result<(), E> {
        let locations = &self.locations;
        let mut rows = rows.map(|(entity, tick)| {
            let location = locations.get(entity.slot() as usize).copied().flatten();
            (entity, tick, location)
        });
        let mut pending = rows.next();
        while let Some((mut entity, mut tick, location)) = pending {
            let found = location.and_then(|location| {
                let signature = &self.signatures[location.archetype as usize];
                Some((location, signature.position(component_index)?))
            });
            let Some((mut location, at)) = found else {
                return visit(entity, tick, None);
            };
            let archetype = location.archetype;
            let columns = &mut self.columns[archetype as usize];
            let Some(mut cells) = bind::<T>(&mut *columns[at]) else {
                let wanted = &mut [(at, TypeId::of::<T>(), STAMP)];
                stamp_unbound_row(columns, wanted, location.row() as usize, tick);
                return visit(entity, tick, None);
            };
            // Ask for the next row, and so issue its tick, only after a successful visit.
            loop {
                let row = location.row() as usize;
                let value = if STAMP {
                    cells.stamp(row, tick)
                } else {
                    cells.get(row)
                };
                visit(entity, tick, value)?;
                pending = rows.next();
                match pending {
                    Some((next, next_tick, Some(at))) if at.archetype == archetype => {
                        (entity, tick, location) = (next, next_tick, at);
                    }
                    _ => break,
                }
            }
        }
        Ok(())
    }

    pub fn remove_table_index(&mut self, entity: EntityId, component_index: u32) -> bool {
        let Some(source) = self.location(entity) else {
            return false;
        };
        let dest = self.remove_destination(source.archetype, component_index);
        if dest == Some(source.archetype) {
            return false;
        }
        self.relocate_entity(entity, dest, None);
        true
    }

    pub fn remove_table<T: 'static>(
        &mut self,
        entity: EntityId,
        component_index: u32,
    ) -> Option<T> {
        let source = self.location(entity)?.archetype;
        let dest = self.remove_destination(source, component_index);
        if dest == Some(source) {
            return None;
        }
        let mut removed = None;
        self.relocate_entity(entity, dest, Some(&mut removed));
        removed
    }

    pub fn table_component_indices(&self, entity: EntityId) -> &[u32] {
        self.location(entity)
            .map(|loc| {
                self.signatures[loc.archetype as usize]
                    .components
                    .as_slice()
            })
            .unwrap_or_default()
    }

    pub(crate) fn has_component(&self, entity: EntityId, component_index: u32) -> bool {
        let Some(location) = self.location(entity) else {
            return false;
        };
        self.signatures[location.archetype as usize].contains(component_index)
    }

    pub(crate) fn signature_count(&self) -> usize {
        self.signatures.len()
    }

    pub(crate) fn archetypes_with_component(&self, component_index: u32) -> Vec<usize> {
        self.signatures
            .iter()
            .enumerate()
            .filter(|(_, signature)| signature.contains(component_index))
            .map(|(index, _)| index)
            .collect()
    }

    pub(crate) fn component_population(&self, component_index: u32) -> usize {
        self.signatures
            .iter()
            .zip(&self.entity_slots)
            .filter(|(signature, _)| signature.contains(component_index))
            .map(|(_, slots)| slots.len())
            .sum()
    }

    /// Archetypes satisfying all table terms, with their row slots; sparse terms are checked
    /// elsewhere.
    pub(crate) fn runs<'a>(
        &'a self,
        terms: &'a [Term],
    ) -> impl Iterator<Item = (usize, &'a [u32])> {
        self.signatures
            .iter()
            .zip(&self.entity_slots)
            .enumerate()
            .filter(move |(_, (signature, _))| signature.satisfies(terms))
            .map(|(archetype, (_, slots))| (archetype, slots.as_slice()))
    }

    /// Added or changed ticks of one column, by row, or none when the table lacks it.
    pub(crate) fn run_ticks(&self, archetype: usize, component: u32, added: bool) -> &[u64] {
        match self.signatures[archetype].position(component) {
            Some(column) => self.columns[archetype][column].ticks(added),
            None => &[],
        }
    }

    /// [`Self::runs`] with the columns of each archetype.
    pub(crate) fn tables_mut<'a>(
        &'a mut self,
        terms: &'a [Term],
    ) -> impl Iterator<Item = Table<'a>> {
        self.signatures
            .iter()
            .zip(&self.entity_slots)
            .zip(&mut self.columns)
            .filter(move |((signature, _), _)| signature.satisfies(terms))
            .map(|((signature, slots), columns)| Table {
                slots,
                signature,
                columns,
            })
    }

    pub(crate) fn run(&self, archetype: usize, terms: &[Term]) -> &[u32] {
        if self.signatures[archetype].satisfies(terms) {
            &self.entity_slots[archetype]
        } else {
            &[]
        }
    }

    /// After an empty table, discard only a provably empty prefix of a sorted driver list.
    pub(crate) fn skip_empty_prefix<'a>(&self, rest: &'a [usize]) -> &'a [usize] {
        if rest.len() < 4 {
            return rest;
        }
        let first = rest[0];
        let first_word = first / WORD_BITS;
        let last = rest[rest.len() - 1];
        let last_word = last / WORD_BITS;
        // Probe at most one bitmap word per two remaining driver entries. A
        // handful of widely scattered signatures is cheaper to check directly.
        if last_word - first_word >= rest.len() / 2 {
            return rest;
        }
        let mut mask = usize::MAX << (first % WORD_BITS);
        for (offset, &word) in self.occupied[first_word..=last_word].iter().enumerate() {
            let live = word & mask;
            if live != 0 {
                let next = (first_word + offset) * WORD_BITS + live.trailing_zeros() as usize;
                if next > last {
                    return &[];
                }
                // The next live table may be unrelated. Resume at the first driver
                // ID >= next; distinct IDs limit the search even for a long list.
                let prefix = &rest[..(next - first).min(rest.len())];
                return &rest[prefix.partition_point(|&id| id < next)..];
            }
            mask = usize::MAX;
        }
        &[]
    }

    pub(crate) fn table_added_tick(
        &self,
        entity: EntityId,
        component_index: u32,
    ) -> Option<ChangeTick> {
        let location = self.location(entity)?;
        let archetype = location.archetype as usize;
        let column = self.signatures[archetype].position(component_index)?;
        let row = location.row() as usize;
        self.columns[archetype][column].added_tick(row)
    }

    pub(crate) fn table_changed_tick(
        &self,
        entity: EntityId,
        component_index: u32,
    ) -> Option<ChangeTick> {
        let location = self.location(entity)?;
        let archetype = location.archetype as usize;
        let column = self.signatures[archetype].position(component_index)?;
        let row = location.row() as usize;
        self.columns[archetype][column].changed_tick(row)
    }

    pub fn remove_entity(&mut self, entity: EntityId) {
        if self.location(entity).is_none() {
            self.clear_location(entity);
            return;
        }
        self.relocate_entity(entity, None, None);
    }

    fn add_destination(&mut self, source: Option<u32>, component: u32) -> u32 {
        if let Some(edge) = self.last_transition {
            if edge.component == component && edge.without == source {
                return edge.with;
            }
        }
        let empty = Signature::empty();
        let current = match source {
            Some(source) if self.signatures[source as usize].contains(component) => return source,
            Some(source) => &self.signatures[source as usize],
            None => &empty,
        };
        let found = self
            .signatures
            .iter()
            .position(|existing| existing.adds(current, component));
        let with = match found {
            Some(index) => index as u32,
            None => self.create_archetype(current.clone().with_added(component)),
        };
        self.last_transition = Some(Transition {
            component,
            without: source,
            with,
        });
        with
    }

    fn remove_destination(&mut self, source: u32, component: u32) -> Option<u32> {
        if let Some(edge) = self
            .last_transition
            .filter(|edge| edge.component == component && edge.with == source)
        {
            return edge.without;
        }
        let current = &self.signatures[source as usize];
        if !current.contains(component) {
            return Some(source);
        }
        let without = if current.components.len() == 1 {
            None
        } else {
            let found = self
                .signatures
                .iter()
                .position(|existing| current.adds(existing, component));
            Some(match found {
                Some(index) => index as u32,
                None => self.create_archetype(current.clone().with_removed(component)),
            })
        };
        self.last_transition = Some(Transition {
            component,
            without,
            with: source,
        });
        without
    }

    fn place_entity(&mut self, entity: EntityId, destination: Option<u32>) -> u32 {
        let Some(dest) = destination else {
            if self.location(entity).is_some() {
                self.relocate_entity(entity, None, None);
            }
            self.clear_location(entity);
            return 0;
        };

        if let Some(source) = self.location(entity) {
            if source.archetype == dest {
                return source.row();
            }
            return self.relocate_entity(entity, Some(dest), None);
        }

        self.append_entity_slot(entity, dest)
    }

    fn append_entity_slot(&mut self, entity: EntityId, archetype: u32) -> u32 {
        let index = archetype as usize;
        let slots = &mut self.entity_slots[index];
        let row = slots.len();
        slots.push(entity.slot());
        if row == 0 {
            self.occupied[index / WORD_BITS] |= 1 << (index % WORD_BITS);
        }
        let location = Location::from_appended_len(archetype, slots.len());
        *self.ensure_location_slot(entity) = Some(location);
        location.row()
    }

    /// Moves retained columns and their ticks, repairing the source's swap-removed slot.
    ///
    /// Destinations differ by one component; `None` removes all table components. On insertion,
    /// the caller fills the new column after relocation. On removal, locations and retained
    /// columns are settled before the removed value can drop. Whole-row removal uses a guard
    /// to finish the remaining columns if one destructor unwinds; it does not roll back.
    fn relocate_entity(
        &mut self,
        entity: EntityId,
        destination: Option<u32>,
        output: Option<&mut dyn Any>,
    ) -> u32 {
        let source = self.location(entity).expect("entity located");
        let source_archetype = source.archetype as usize;
        let source_row = source.row() as usize;
        self.entity_slots[source_archetype].swap_remove(source_row);
        // Publish the slot's removal before a component destructor can unwind.
        if self.entity_slots[source_archetype].is_empty() {
            self.occupied[source_archetype / WORD_BITS] &=
                !(1usize << (source_archetype % WORD_BITS));
        }
        if source_row < self.entity_slots[source_archetype].len() {
            let repaired_slot = self.entity_slots[source_archetype][source_row];
            self.locations[repaired_slot as usize] = Some(source);
        }

        let Some(dest) = destination else {
            self.clear_location(entity);
            RowRemoval {
                columns: self.columns[source_archetype].iter_mut(),
                row: source_row,
            }
            .run(output);
            return 0;
        };

        let dest_archetype = dest as usize;
        let mut removed_column = None;
        for source_column in 0..self.signatures[source_archetype].components.len() {
            let component_index = self.signatures[source_archetype].components[source_column];
            if !self.signatures[dest_archetype].contains(component_index) {
                debug_assert!(
                    removed_column.is_none(),
                    "a transition removes one component"
                );
                removed_column = Some(source_column);
                continue;
            }
            let dest_column = self.column_position(dest_archetype, component_index);
            self.move_table_row(
                source_archetype,
                source_column,
                source_row,
                dest_archetype,
                dest_column,
            );
        }
        let row = self.append_entity_slot(entity, dest);
        // Retained columns and both locations are settled before the removed value can drop.
        if let Some(column) = removed_column {
            self.columns[source_archetype][column].remove_row(source_row, output);
        }
        row
    }

    fn move_table_row(
        &mut self,
        source_archetype: usize,
        source_column: usize,
        source_row: usize,
        dest_archetype: usize,
        dest_column: usize,
    ) {
        debug_assert_ne!(source_archetype, dest_archetype);
        if source_archetype < dest_archetype {
            let (source_side, dest_side) = self.columns.split_at_mut(dest_archetype);
            source_side[source_archetype][source_column]
                .move_row_to(source_row, dest_side[0][dest_column].as_mut());
        } else {
            let (dest_side, source_side) = self.columns.split_at_mut(source_archetype);
            source_side[0][source_column]
                .move_row_to(source_row, dest_side[dest_archetype][dest_column].as_mut());
        }
    }

    fn create_archetype(&mut self, signature: Signature) -> u32 {
        let mut columns = Vec::with_capacity(signature.components.len());
        for component_index in &signature.components {
            let factory =
                self.column_factories[*component_index as usize].expect("table component factory");
            columns.push(factory());
        }

        let index = self.signatures.len();
        if self.occupied.len() == index / WORD_BITS {
            self.occupied.push(0);
        }
        self.signatures.push(signature);
        self.columns.push(columns);
        self.entity_slots.push(Vec::new());
        index as u32
    }

    fn column_position(&self, archetype: usize, component_index: u32) -> usize {
        self.signatures[archetype]
            .components
            .iter()
            .position(|index| *index == component_index)
            .expect("component in archetype")
    }

    /// The archetype and row that hold the table components of the entity in `slot`.
    #[inline]
    pub(crate) fn locate(&self, slot: u32) -> Option<(u32, usize)> {
        let location = (*self.locations.get(slot as usize)?)?;
        Some((location.archetype, location.row() as usize))
    }

    fn location(&self, entity: EntityId) -> Option<Location> {
        self.locations
            .get(entity.slot() as usize)
            .and_then(|location| *location)
    }

    fn ensure_location_slot(&mut self, entity: EntityId) -> &mut Option<Location> {
        let slot = entity.slot() as usize;
        while self.locations.len() <= slot {
            self.locations.push(None);
        }
        &mut self.locations[slot]
    }

    fn clear_location(&mut self, entity: EntityId) {
        if let Some(slot) = self.locations.get_mut(entity.slot() as usize) {
            *slot = None;
        }
    }
}

pub(crate) fn table_column_factory<T: 'static>() -> TableColumnFactory {
    fn factory<T: 'static>() -> Box<dyn ErasedTableColumn> {
        Box::new(TypedTableColumn::<T>::new())
    }
    factory::<T>
}

impl ComponentRegistry {
    pub(crate) fn is_table_component(&self, component_id: &ComponentId) -> bool {
        matches!(self.storage_kind(component_id), Some(StorageKind::Table))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::ChangeTick;
    use alloc::vec;

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Health(i32);

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Mana(i32);

    fn entity(slot: u32) -> EntityId {
        EntityId::from_parts(slot, 1)
    }

    fn table_storage() -> ArchetypeStorage {
        let mut factories = vec![None, None];
        factories[0] = Some(table_column_factory::<Health>());
        factories[1] = Some(table_column_factory::<Mana>());
        ArchetypeStorage::new(factories)
    }

    #[test]
    fn signature_add_and_remove_are_sorted_and_idempotent() {
        let signature = Signature::empty().with_added(3).with_added(1).with_added(3);
        assert_eq!(signature.components, vec![1, 3]);
        assert_eq!(signature.clone().with_removed(1).components, vec![3]);
        assert_eq!(signature.clone().with_removed(2), signature);
    }

    #[test]
    fn empty_prefix_masks_earlier_bits_and_stops_before_unrelated_live_tables() {
        let mut storage = table_storage();
        let w = WORD_BITS;
        let driver = [1, w - 1, w + 1, w + 3, w + 5, 2 * w, 2 * w + 1, 2 * w + 2];
        // Before first, between driver entries, and after last in the final word.
        storage.occupied = vec![1, 1 << 2, 1 << 3];
        assert_eq!(storage.skip_empty_prefix(&driver), &driver[3..]);
        storage.occupied[1] = 0;
        assert!(storage.skip_empty_prefix(&driver).is_empty());
        storage.occupied[2] |= 1 << 2;
        assert_eq!(storage.skip_empty_prefix(&driver), &driver[7..]);
        let sparse = [1, w, w + 1, 2 * w];
        assert_eq!(storage.skip_empty_prefix(&sparse), sparse.as_slice());
    }

    #[test]
    #[cfg(feature = "std")]
    fn final_slot_is_cleared_before_component_drop_unwinds() {
        struct Panics;
        impl Drop for Panics {
            fn drop(&mut self) {
                panic!("component drop");
            }
        }
        let mut storage = ArchetypeStorage::new(vec![Some(table_column_factory::<Panics>())]);
        storage.insert_table(entity(0), 0, Panics, ChangeTick::from_raw(1));
        assert_eq!(storage.occupied, [1]);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || storage.remove_entity(entity(0))
        ))
        .is_err());
        assert_eq!(storage.occupied, [0]);
    }

    #[test]
    #[cfg(feature = "std")]
    fn despawn_drops_in_column_order_after_repairing_the_removed_column() {
        use alloc::rc::Rc;
        use core::cell::RefCell;
        use std::panic::{catch_unwind, AssertUnwindSafe};

        struct Probe(u32, Rc<RefCell<Vec<u32>>>);
        impl Drop for Probe {
            fn drop(&mut self) {
                self.1.borrow_mut().push(self.0);
                if self.0 == 1 {
                    panic!("second column");
                }
            }
        }

        let drops = Rc::new(RefCell::new(Vec::new()));
        let mut storage = ArchetypeStorage::new(vec![Some(table_column_factory::<Probe>()); 3]);
        for slot in 0..2 {
            for column in 0..3 {
                storage.insert_table(
                    entity(slot),
                    column,
                    Probe(slot * 3 + column, drops.clone()),
                    ChangeTick::from_raw(slot as u64 + 1),
                );
            }
        }
        assert!(catch_unwind(AssertUnwindSafe(|| storage.remove_entity(entity(0)))).is_err());
        assert_eq!(drops.borrow().as_slice(), &[0, 1, 2]);
        assert_eq!(storage.get_table::<Probe>(entity(1), 1).unwrap().0, 4);
        assert_eq!(
            storage.table_added_tick(entity(1), 1),
            Some(ChangeTick::from_raw(2))
        );
        assert_eq!(
            storage.table_changed_tick(entity(1), 1),
            Some(ChangeTick::from_raw(2))
        );
        drop(storage);
        drops.borrow_mut().sort_unstable();
        assert_eq!(drops.borrow().as_slice(), &[0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn insert_replace_and_remove_table_paths() {
        let mut storage = table_storage();
        let tick = ChangeTick::from_raw(1);
        let later = ChangeTick::from_raw(2);
        assert!(storage
            .insert_table(entity(1), 0, Health(3), tick)
            .is_none());
        assert_eq!(
            storage.insert_table(entity(1), 0, Health(9), later),
            Some(Health(3))
        );
        assert_eq!(
            storage.get_table::<Health>(entity(1), 0).map(|h| h.0),
            Some(9)
        );
        assert!(!storage.remove_table_index(entity(1), 1));
        storage.insert_table(entity(1), 1, Mana(2), later);
        assert!(storage.remove_table_index(entity(1), 1));
        assert!(!storage.has_component(entity(1), 1));
        assert!(storage.table_added_tick(entity(1), 0).is_some());
        assert!(storage
            .table_value_and_changed_mut::<Health>(entity(1), 0)
            .is_some());
    }

    #[test]
    fn table_pairs_cover_both_column_orders_and_stamp_only_mutable_columns() {
        let mut storage = table_storage();
        let (added, later) = (ChangeTick::from_raw(2), ChangeTick::from_raw(3));
        let id = entity(30);
        storage.insert_table(id, 0, Health(5), added);
        let rows = || core::iter::once((id, later));
        assert!(storage
            .visit_pairs::<true, Health, Health, _>((0, 0), rows(), |_| (), |_, _, _| Ok(()))
            .is_err());
        assert!(storage
            .visit_pairs::<true, Health, Mana, _>((0, 1), rows(), |_| (), |_, _, _| Ok(()))
            .is_err());
        storage.insert_table(id, 1, Mana(6), added);

        storage
            .visit_pairs::<false, Health, Mana, _>(
                (0, 1),
                rows(),
                |_| (),
                |_, health, mana| {
                    health.0 += mana.0;
                    Ok(())
                },
            )
            .expect("forward");
        assert_eq!(storage.table_changed_tick(id, 0), Some(later));
        assert_eq!(storage.table_changed_tick(id, 1), Some(added));
        storage
            .visit_pairs::<true, Mana, Health, _>(
                (1, 0),
                rows(),
                |_| (),
                |_, mana, health| {
                    mana.0 += health.0;
                    Ok(())
                },
            )
            .expect("reverse");
        assert_eq!(storage.table_changed_tick(id, 1), Some(later));
        assert_eq!(storage.get_table::<Health>(id, 0), Some(&Health(11)));
        assert_eq!(storage.get_table::<Mana>(id, 1), Some(&Mana(17)));
    }

    #[test]
    fn placing_empty_signature_clears_existing_and_missing_locations() {
        let mut storage = table_storage();
        let tick = ChangeTick::from_raw(3);
        let present = entity(31);
        storage.insert_table(present, 0, Health(1), tick);
        assert_eq!(storage.place_entity(present, None), 0);
        assert!(storage.location(present).is_none());
        assert_eq!(storage.place_entity(entity(32), None), 0);
    }

    #[test]
    fn has_component_and_remove_entity_clear_location() {
        let mut storage = table_storage();
        let tick = ChangeTick::from_raw(3);
        storage.insert_table(entity(3), 0, Health(2), tick);
        assert!(storage.has_component(entity(3), 0));
        assert!(!storage.has_component(entity(9), 0));
        storage.remove_entity(entity(3));
        assert!(!storage.has_component(entity(3), 0));
    }

    #[test]
    fn place_entity_reuses_row_when_signature_unchanged() {
        let mut storage = table_storage();
        let tick = ChangeTick::from_raw(4);
        storage.insert_table(entity(4), 0, Health(1), tick);
        let before = storage.get_table::<Health>(entity(4), 0).copied();
        storage.insert_table(entity(4), 0, Health(2), tick);
        assert_eq!(
            storage.get_table::<Health>(entity(4), 0).copied(),
            before.map(|_| Health(2))
        );
    }

    #[test]
    fn wide_table_lookup_preserves_values_across_a_missing_component_index() {
        let mut storage = ArchetypeStorage::new(vec![Some(table_column_factory::<u32>()); 18]);
        let tick = ChangeTick::from_raw(5);
        let id = entity(6);
        for index in (0..18).rev().filter(|&index| index != 8) {
            storage.insert_table(id, index, 100 + index, tick);
        }
        assert_eq!(storage.remove_table::<u32>(id, 8), None);
        assert!(storage.table_value_and_changed_mut::<u32>(id, 8).is_none());
        assert_eq!(storage.table_added_tick(id, 8), None);
        assert_eq!(storage.table_changed_tick(id, 8), None);
        for index in 0..18 {
            let expected = (index != 8).then_some(100 + index);
            assert_eq!(storage.get_table::<u32>(id, index).copied(), expected);
        }
    }

    #[test]
    fn insert_second_table_component_reuses_existing_row_when_present() {
        let mut storage = table_storage();
        let tick = ChangeTick::from_raw(7);
        storage.insert_table(entity(8), 0, Health(1), tick);
        storage.insert_table(entity(9), 0, Health(2), tick);
        storage.insert_table(entity(8), 1, Mana(3), tick);
        storage.insert_table(entity(9), 1, Mana(4), tick);
        assert_eq!(
            storage.get_table::<Mana>(entity(8), 1).copied(),
            Some(Mana(3))
        );
        assert_eq!(
            storage.get_table::<Mana>(entity(9), 1).copied(),
            Some(Mana(4))
        );
    }

    #[test]
    fn repeated_transitions_distinguish_source_and_component() {
        let mut storage = table_storage();
        let tick = ChangeTick::from_raw(1);
        let mixed = entity(1);
        let single = entity(2);
        storage.insert_table(mixed, 0, Health(1), tick);
        storage.insert_table(mixed, 1, Mana(2), tick);
        storage.insert_table(single, 1, Mana(3), tick);

        for _ in 0..2 {
            assert_eq!(storage.remove_table::<Mana>(single, 1), Some(Mana(3)));
            assert!(storage.location(single).is_none());
            assert_eq!(storage.remove_table::<Mana>(mixed, 1), Some(Mana(2)));
            assert_eq!(storage.get_table::<Health>(mixed, 0), Some(&Health(1)));
            storage.insert_table(mixed, 1, Mana(2), tick);
            storage.insert_table(single, 1, Mana(3), tick);
        }

        assert!(storage.remove_table_index(mixed, 1));
        storage.insert_table(mixed, 1, Mana(4), tick);
        assert_eq!(storage.remove_table::<Health>(mixed, 0), Some(Health(1)));
        assert_eq!(storage.get_table::<Mana>(mixed, 1), Some(&Mana(4)));
        assert_eq!(storage.remove_table::<Mana>(mixed, 1), Some(Mana(4)));
        assert!(!storage.remove_table_index(mixed, 1));
        assert_eq!(storage.get_table::<Mana>(single, 1), Some(&Mana(3)));
        assert_eq!(storage.signatures.len(), 3);
    }

    #[test]
    fn migration_column_write_uses_replace_when_len_exceeds_row() {
        let mut storage = table_storage();
        let tick = ChangeTick::from_raw(9);
        storage.insert_table(entity(40), 0, Health(1), tick);
        storage.insert_table(entity(40), 1, Mana(1), tick);
        let archetype = storage.location(entity(40)).expect("located").archetype as usize;
        assert_eq!(
            storage.write_table_value(archetype, 1, 0, Mana(7), tick),
            Some(Mana(1))
        );
        assert_eq!(
            storage.get_table::<Mana>(entity(40), 1).map(|m| m.0),
            Some(7)
        );
    }

    #[test]
    fn insert_table_migration_replaces_when_target_column_is_longer_than_row() {
        let mut storage = table_storage();
        let tick = ChangeTick::from_raw(8);
        storage.insert_table(entity(20), 0, Health(1), tick);
        storage.insert_table(entity(20), 1, Mana(3), tick);
        storage.insert_table(entity(21), 0, Health(2), tick);
        let archetype = storage.location(entity(20)).expect("located").archetype as usize;
        assert_eq!(
            storage.write_table_value(archetype, 1, 1, Mana(99), tick),
            None
        );
        assert_eq!(storage.insert_table(entity(21), 1, Mana(5), tick), None);
        assert_eq!(
            storage.get_table::<Mana>(entity(21), 1).map(|m| m.0),
            Some(5)
        );
    }

    #[test]
    fn place_entity_returns_existing_row_for_current_archetype() {
        let mut storage = table_storage();
        let tick = ChangeTick::from_raw(6);
        storage.insert_table(entity(7), 0, Health(1), tick);
        let location = storage.location(entity(7)).expect("location");
        let row = storage.place_entity(entity(7), Some(location.archetype));
        assert_eq!(row, location.row());
    }
}
