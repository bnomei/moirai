//! Archetype-grouped table storage with entity migration.
//!
//! Entities sharing the same table-component signature live in one archetype row set.
//! Membership changes relocate rows while preserving the retained components' change ticks.
//! Locations and rows use entity slots, not generations; World validates handles and removes
//! rows before recycling slots. Entities without table components have no archetype location.

use crate::component::{ComponentId, ComponentRegistry, StorageKind};
use crate::downcast::Erased;
use crate::entity::EntityId;
use crate::storage::table::{put, Cells, ErasedTableColumn, Ticks, TypedTableColumn};
use crate::time::ChangeTick;
use crate::world::query::plan::Term;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::any::{Any, TypeId};
use core::num::NonZeroU32;

pub(crate) type TableColumnFactory = fn() -> Erased<dyn ErasedTableColumn>;

const WORD_BITS: usize = usize::BITS as usize;
const ALIGNED: &str = "table columns and entity slots stay aligned";

/// Preserves partial change stamping when a widened query names the wrong column type.
/// Physical column order determines which mutable columns are stamped before the first type
/// mismatch stops acquisition. `wanted` contains column positions, requested types, and stamps.
#[cold]
fn stamp_unbound_row(
    columns: &mut [Erased<dyn ErasedTableColumn>],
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
    columns: &mut [Erased<dyn ErasedTableColumn>],
    a: usize,
    b: usize,
) -> (
    &mut Erased<dyn ErasedTableColumn>,
    &mut Erased<dyn ErasedTableColumn>,
) {
    let (low, high) = columns.split_at_mut(a.max(b));
    if a < b {
        (&mut low[a], &mut high[0])
    } else {
        (&mut high[0], &mut low[b])
    }
}

/// Exclusive row-aligned view of one archetype for in-place query visitation.
/// Column access requires present indices with matching types; a pair must use distinct indices.
/// Table-term filtering does not validate types or sparse membership; callers check those.
pub(crate) struct Table<'a> {
    pub slots: &'a [u32],
    signature: &'a Signature,
    columns: &'a mut [Erased<dyn ErasedTableColumn>],
}

impl<'a> Table<'a> {
    #[inline(always)]
    pub(crate) fn column<T: 'static>(self, index: usize) -> Cells<'a, T> {
        let at = self.signature.column(index as u32).expect(ALIGNED);
        bind(&mut self.columns[at]).expect(ALIGNED)
    }

    #[inline(always)]
    pub(crate) fn column_pair<A: 'static, B: 'static>(
        self,
        index_a: usize,
        index_b: usize,
    ) -> (Cells<'a, A>, Cells<'a, B>) {
        let at = |index| self.signature.column(index as u32).expect(ALIGNED);
        let (a, b) = two_columns(self.columns, at(index_a), at(index_b));
        (bind(a).expect(ALIGNED), bind(b).expect(ALIGNED))
    }
}

fn bind<T: 'static>(column: &mut Erased<dyn ErasedTableColumn>) -> Option<Cells<'_, T>> {
    let column = column.downcast_mut::<TypedTableColumn<T>>()?;
    Some(column.cells())
}

/// Sorted set of table component indices that identifies one archetype.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Signature {
    components: Vec<u32>,
    /// Column of each component index below 32, or [`NO_COLUMN`].
    near: [u8; 32],
}

/// No column has this number: component indices below 32 are among the first 32 columns.
const NO_COLUMN: u8 = u8::MAX;

impl Signature {
    fn new(components: Vec<u32>) -> Self {
        let mut near = [NO_COLUMN; 32];
        for (column, &index) in components.iter().enumerate() {
            if let Some(near) = near.get_mut(index as usize) {
                *near = column as u8;
            }
        }
        Self { components, near }
    }

    fn contains(&self, component_index: u32) -> bool {
        match self.near.get(component_index as usize) {
            Some(&column) => column != NO_COLUMN,
            None => self.components.binary_search(&component_index).is_ok(),
        }
    }

    /// Checks table terms only; sparse terms are evaluated against per-entity membership.
    #[inline(never)]
    fn satisfies(&self, terms: &[Term]) -> bool {
        terms
            .iter()
            .all(|term| !term.table || self.contains(term.index) == term.wanted)
    }

    #[inline(always)]
    fn column(&self, component_index: u32) -> Option<usize> {
        match self.near.get(component_index as usize) {
            Some(&column) => (column != NO_COLUMN).then_some(column as usize),
            None => self.far_column(component_index),
        }
    }

    #[inline(never)]
    fn far_column(&self, component_index: u32) -> Option<usize> {
        self.components.binary_search(&component_index).ok()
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
    columns: core::slice::IterMut<'a, Erased<dyn ErasedTableColumn>>,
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

/// Cached transition that adds an absent component or removes a present one.
/// Archetype indices are append-only, so cached destinations remain valid.
#[derive(Clone, Copy)]
struct Edge {
    component: u32,
    /// `None` is the empty signature, which has no table.
    destination: Option<u32>,
    /// Position of the component in the larger of the two signatures.
    column: u32,
}

/// Table-backed component storage keyed by archetype signature and entity slot.
pub(crate) struct ArchetypeStorage {
    column_factories: Vec<Option<TableColumnFactory>>,
    signatures: Vec<Signature>,
    columns: Vec<Vec<Erased<dyn ErasedTableColumn>>>,
    entity_slots: Vec<Vec<u32>>,
    // Bit i is set exactly while entity_slots[i] is nonempty. Shared by every driver.
    occupied: Vec<usize>,
    locations: Vec<Option<Location>>,
    /// Cached transitions by source archetype and changed component.
    edges: Vec<Vec<Edge>>,
    /// Cached transitions from the empty table signature.
    root_edges: Vec<Edge>,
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
            edges: Vec::new(),
            root_edges: Vec::new(),
        }
    }

    pub fn insert_table<T: 'static>(
        &mut self,
        entity: EntityId,
        component_index: u32,
        value: T,
        tick: ChangeTick,
    ) -> Option<T> {
        let (values, row) = self.admit(entity, component_index, tick);
        put(values, row, value)
    }

    /// Establishes the component's row and stamps its ticks before returning values for [`put`].
    /// The caller must write the value next; a new component's row is at the column's end.
    pub(crate) fn admit(
        &mut self,
        entity: EntityId,
        component: u32,
        tick: ChangeTick,
    ) -> (&mut dyn Any, usize) {
        let (archetype, column, row) = self.find_cell(entity, component);
        let (ticks, values) = self.columns[archetype][column].parts();
        ticks.stamp(row, tick);
        (values, row)
    }

    pub(crate) fn column_parts(
        &mut self,
        archetype: u32,
        column: u32,
    ) -> (&mut Ticks, &mut dyn Any) {
        self.columns[archetype as usize][column as usize].parts()
    }

    /// Resolves a component's cell, relocating the entity if the component is absent.
    /// A newly added cell is at the column's end and must be filled by the caller.
    fn find_cell(&mut self, entity: EntityId, component: u32) -> (usize, usize, usize) {
        let location = self.location(entity);
        if let Some(location) = location {
            let archetype = location.archetype as usize;
            if let Some(column) = self.signatures[archetype].column(component) {
                return (archetype, column, location.row() as usize);
            }
        }
        let edge = self.edge(location.map(|at| at.archetype), component, false);
        let archetype = edge.destination.expect("a table holds the added component");
        let row = match location {
            Some(source) => self.relocate_entity(entity, source, edge, None),
            None => self.append_entity_slot(entity, archetype),
        };
        (archetype as usize, edge.column as usize, row as usize)
    }

    #[inline(always)]
    pub fn get_table<T: 'static>(&self, entity: EntityId, component_index: u32) -> Option<&T> {
        let (archetype, row) = self.locate(entity.slot())?;
        let column = self.column_of(archetype, component_index)?;
        self.column_values(archetype, column)?.get(row)
    }

    #[inline(always)]
    pub(crate) fn column_of(&self, archetype: u32, component_index: u32) -> Option<u32> {
        let column = self.signatures[archetype as usize].column(component_index)?;
        Some(column as u32)
    }

    /// The values in a column of the given archetype, if the column holds `T`.
    #[inline(always)]
    pub(crate) fn column_values<T: 'static>(&self, archetype: u32, column: u32) -> Option<&[T]> {
        let column = &self.columns[archetype as usize][column as usize];
        Some(column.downcast_ref::<TypedTableColumn<T>>()?.values())
    }

    pub(crate) fn table_values<T: 'static>(&self, archetype: usize, index: u32) -> Option<&[T]> {
        let column = self.signatures[archetype].column(index)?;
        self.column_values(archetype as u32, column as u32)
    }

    pub(crate) fn table_value_and_changed_mut<T: 'static>(
        &mut self,
        entity: EntityId,
        component_index: u32,
    ) -> Option<(&mut T, &mut u64)> {
        let location = self.location(entity)?;
        let archetype = location.archetype as usize;
        let column = self.signatures[archetype].column(component_index)?;
        self.columns[archetype][column]
            .downcast_mut::<TypedTableColumn<T>>()?
            .value_and_changed_mut(location.row() as usize)
    }

    /// Visits two distinct columns, resolving their types once per consecutive archetype run.
    /// Marks A changed on each visit and B only when `STAMP_B` is true.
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
            let col_a = signature.column(index_a).ok_or_else(|| missing(entity))?;
            let col_b = signature.column(index_b).ok_or_else(|| missing(entity))?;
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
            let at = self.signatures[archetype as usize].column(component_index as u32);
            let mut cells =
                at.map(|at| bind::<T>(&mut self.columns[archetype as usize][at]).expect(ALIGNED));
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
                Some((location, signature.column(component_index)?))
            });
            let Some((mut location, at)) = found else {
                return visit(entity, tick, None);
            };
            let archetype = location.archetype;
            let columns = &mut self.columns[archetype as usize];
            let Some(mut cells) = bind::<T>(&mut columns[at]) else {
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
                visit(entity, tick, Some(value.expect(ALIGNED)))?;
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
        self.remove_component(entity, component_index, None)
    }

    pub fn remove_table<T: 'static>(
        &mut self,
        entity: EntityId,
        component_index: u32,
    ) -> Option<T> {
        let mut removed = None;
        self.remove_component(entity, component_index, Some(&mut removed));
        removed
    }

    /// Whether the entity had the component. `output` receives its value instead of dropping it.
    fn remove_component(
        &mut self,
        entity: EntityId,
        component: u32,
        output: Option<&mut dyn Any>,
    ) -> bool {
        let Some(source) = self.location(entity) else {
            return false;
        };
        if self.signatures[source.archetype as usize]
            .column(component)
            .is_none()
        {
            return false;
        }
        let edge = self.edge(Some(source.archetype), component, true);
        self.relocate_entity(entity, source, edge, output);
        true
    }

    /// Returns the component index at `column`; columns are sorted by component index.
    pub(crate) fn component_at(&self, archetype: u32, column: usize) -> Option<u32> {
        let signature = &self.signatures[archetype as usize];
        signature.components.get(column).copied()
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

    /// Append matches starting at `first`. Return the total signature count as the next scan offset.
    #[inline(never)]
    pub(crate) fn extend_with_component(
        &self,
        component_index: u32,
        first: usize,
        list: &mut Vec<usize>,
    ) -> usize {
        let count = self.signatures.len();
        list.extend((first..count).filter(|&at| self.signatures[at].contains(component_index)));
        count
    }

    pub(crate) fn component_population(&self, component_index: u32) -> usize {
        self.signatures
            .iter()
            .zip(&self.entity_slots)
            .filter(|(signature, _)| signature.contains(component_index))
            .map(|(_, slots)| slots.len())
            .sum()
    }

    /// Archetypes with rows that satisfy all table terms, with their row slots; sparse terms are
    /// checked elsewhere.
    pub(crate) fn runs<'a>(
        &'a self,
        terms: &'a [Term],
    ) -> impl Iterator<Item = (usize, &'a [u32])> {
        self.signatures
            .iter()
            .zip(&self.entity_slots)
            .enumerate()
            .filter(move |(_, (signature, slots))| !slots.is_empty() && signature.satisfies(terms))
            .map(|(archetype, (_, slots))| (archetype, slots.as_slice()))
    }

    /// Returns row-aligned added or changed ticks, or an empty slice if the column is absent.
    pub(crate) fn run_ticks(&self, archetype: usize, component: u32, added: bool) -> &[u64] {
        match self.signatures[archetype].column(component) {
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
            .filter(move |((signature, slots), _)| !slots.is_empty() && signature.satisfies(terms))
            .map(|((signature, slots), columns)| Table {
                slots,
                signature,
                columns,
            })
    }

    pub(crate) fn run(&self, archetype: usize, terms: &[Term]) -> &[u32] {
        let slots = &self.entity_slots[archetype];
        if !slots.is_empty() && self.signatures[archetype].satisfies(terms) {
            slots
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
        let column = self.signatures[archetype].column(component_index)?;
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
        let column = self.signatures[archetype].column(component_index)?;
        let row = location.row() as usize;
        self.columns[archetype][column].changed_tick(row)
    }

    pub fn remove_entity(&mut self, entity: EntityId) {
        if let Some(source) = self.location(entity) {
            self.detach_slot(source);
            self.drop_row(entity, source, None);
        }
    }

    fn edge(&mut self, source: Option<u32>, component: u32, removes: bool) -> Edge {
        let known = match source {
            Some(source) => &self.edges[source as usize],
            None => &self.root_edges,
        };
        match known.iter().find(|edge| edge.component == component) {
            Some(&edge) => edge,
            None => self.find_edge(source, component, removes),
        }
    }

    #[cold]
    #[inline(never)]
    fn find_edge(&mut self, source: Option<u32>, component: u32, removes: bool) -> Edge {
        let current = source.map_or(&[][..], |source| {
            &self.signatures[source as usize].components
        });
        // The caller found the component absent before an addition and present before a removal.
        let column = current.partition_point(|&at| at < component);
        let (low, high) = current.split_at(column);
        let (added, high) = match removes {
            true => (None, &high[1..]),
            false => (Some(component), high),
        };
        let wanted = || low.iter().copied().chain(added).chain(high.iter().copied());
        let known = |signature: &Signature| signature.components.iter().copied().eq(wanted());
        let destination = match self.signatures.iter().position(known) {
            Some(index) => Some(index as u32),
            None if wanted().next().is_none() => None,
            None => {
                let components = wanted().collect();
                Some(self.create_archetype(Signature::new(components)))
            }
        };
        let edge = Edge {
            component,
            destination,
            column: column as u32,
        };
        match source {
            Some(source) => self.edges[source as usize].push(edge),
            None => self.root_edges.push(edge),
        }
        edge
    }

    /// Follows cached transitions from the empty signature, consuming the first missing
    /// transition's component before returning the last known archetype.
    pub(crate) fn follow(&self, path: &mut impl Iterator<Item = u32>) -> Option<u32> {
        let mut destination: Option<u32> = None;
        for component in path {
            let Some(next) = self.step(destination, component) else {
                break;
            };
            destination = next;
        }
        destination
    }

    /// Follows the cached transition that adds `component`, if there is one.
    #[inline]
    pub(crate) fn step(&self, source: Option<u32>, component: u32) -> Option<Option<u32>> {
        let known = source.map_or(&self.root_edges, |at| &self.edges[at as usize]);
        let edge = known.iter().find(|edge| edge.component == component)?;
        Some(edge.destination)
    }

    /// Number of columns.
    pub(crate) fn width(&self, archetype: u32) -> usize {
        self.columns[archetype as usize].len()
    }

    /// Appends a row for an entity without table components. The caller must fill all columns
    /// before anything can read or remove the row.
    pub(crate) fn append_entity_slot(&mut self, entity: EntityId, archetype: u32) -> u32 {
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

    /// Swap-removes a slot and repairs the moved slot's location and archetype occupancy.
    /// The caller must settle the columns and the removed entity's location.
    fn detach_slot(&mut self, source: Location) {
        let archetype = source.archetype as usize;
        let row = source.row() as usize;
        let slots = &mut self.entity_slots[archetype];
        slots.swap_remove(row);
        if let Some(&moved) = slots.get(row) {
            self.locations[moved as usize] = Some(source);
        } else if slots.is_empty() {
            self.occupied[archetype / WORD_BITS] &= !(1usize << (archetype % WORD_BITS));
        }
    }

    /// Clears a detached entity's location before removing its column values.
    /// `output` is valid only for a single-column row; removal completes during unwinding.
    fn drop_row(&mut self, entity: EntityId, source: Location, output: Option<&mut dyn Any>) {
        self.locations[entity.slot() as usize] = None;
        RowRemoval {
            columns: self.columns[source.archetype as usize].iter_mut(),
            row: source.row() as usize,
        }
        .run(output);
    }

    /// Moves a row along `edge` with its ticks. On insertion, the caller fills the new column
    /// afterwards. On removal, locations and retained columns are settled before the removed value
    /// can drop.
    fn relocate_entity(
        &mut self,
        entity: EntityId,
        source: Location,
        edge: Edge,
        output: Option<&mut dyn Any>,
    ) -> u32 {
        self.detach_slot(source);
        let Some(destination) = edge.destination else {
            self.drop_row(entity, source, output);
            return 0;
        };
        let (from, to) = (source.archetype as usize, destination as usize);
        let (row, column) = (source.row() as usize, edge.column as usize);
        let (low, high) = self.columns.split_at_mut(from.max(to));
        let (old, new) = if from < to {
            (&mut low[from], &mut high[0])
        } else {
            (&mut high[0], &mut low[to])
        };
        // Sorted signatures align retained columns on either side of the changed component.
        let removes = old.len() > new.len();
        let (old_low, old_high) = old.split_at_mut(column);
        let (new_low, new_high) = new.split_at_mut(column);
        let old_high = &mut old_high[usize::from(removes)..];
        let new_high = &mut new_high[usize::from(!removes)..];
        for (old, new) in old_low.iter_mut().zip(new_low) {
            old.move_row_to(row, new);
        }
        for (old, new) in old_high.iter_mut().zip(new_high) {
            old.move_row_to(row, new);
        }
        let new_row = self.append_entity_slot(entity, destination);
        if removes {
            self.columns[from][column].remove_row(row, output);
        }
        new_row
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
        self.edges.push(Vec::new());
        index as u32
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
        if self.locations.len() <= slot {
            self.locations.resize(slot + 1, None);
        }
        &mut self.locations[slot]
    }
}

pub(crate) fn table_column_factory<T: 'static>() -> TableColumnFactory {
    fn factory<T: 'static>() -> Erased<dyn ErasedTableColumn> {
        Erased::new(Box::new(TypedTableColumn::<T>::new()))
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
    fn every_order_of_changes_meets_in_the_same_sorted_archetypes() {
        let factory = Some(table_column_factory::<Health>());
        let mut storage = ArchetypeStorage::new(vec![factory; 3]);
        let tick = ChangeTick::from_raw(1);
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for (slot, order) in (0..).zip(orders) {
            for component in order {
                let value = Health(10 * slot as i32 + component as i32);
                assert_eq!(
                    storage.insert_table(entity(slot), component, value, tick),
                    None
                );
            }
        }
        // One archetype for each set of components, however it was reached.
        let mut sets: Vec<_> = storage.signatures.iter().map(|s| &s.components).collect();
        sets.sort();
        let expected: [&[u32]; 7] = [&[0], &[0, 1], &[0, 1, 2], &[0, 2], &[1], &[1, 2], &[2]];
        assert_eq!(sets, expected);

        for (slot, order) in (0..).zip(orders) {
            for component in order {
                let value = Health(10 * slot as i32 + component as i32);
                let removed = storage.remove_table::<Health>(entity(slot), component);
                assert_eq!(removed, Some(value));
            }
            assert_eq!(storage.locate(slot), None);
        }
        assert_eq!(storage.signature_count(), expected.len());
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
    fn removing_an_entity_clears_existing_and_missing_locations() {
        let mut storage = table_storage();
        let tick = ChangeTick::from_raw(3);
        let present = entity(31);
        storage.insert_table(present, 0, Health(1), tick);
        storage.remove_entity(present);
        assert!(storage.location(present).is_none());
        storage.remove_entity(entity(32));
        assert!(storage.location(entity(32)).is_none());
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
    fn replacing_a_value_keeps_the_row() {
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
}
