//! Typed query iterators backing [`Query1`] and [`Query2`].
//!
//! One walker drives both. It takes candidates from sparse dense slots, archetype tables, exact
//! id lists, or materialized ids, and reads each component from a column it resolved beforehand.
//! Filtering preserves source order: exact ids retain caller order, materialized ids retain
//! their stored order, and uncached rows follow the selected storage driver.
//! Change-detection cursors commit the captured upper tick on exhaustion, not on partial iteration.
//!
//! Covariant widening must not reuse columns that a fresh typed lookup would reject. Such walks
//! stop yielding when their component type key changes. A single-component sparse-driver walk
//! instead holds the store's typed value slice, which remains valid under widening.

use core::any::TypeId;
use core::hash::{Hash, Hasher};

use crate::entity::EntityId;
use crate::hash::FnvHasher;
use crate::query::{QueryCursor, QueryError};
use crate::storage::TypedSparseStorage;
use crate::world::query::filter::{Rows, Settled, Window, WindowTicks};
use crate::world::query::plan::{ResolvedPlan, TraversalSource};
use crate::world::World;

/// Lazy read iterator over one component type and its resolved query plan.
pub struct Query1<'w, 'c, T: 'static> {
    walk: Walk<'w, 'c, Column<'w, T>>,
}

/// Lazy read iterator over two component types and their resolved query plan.
pub struct Query2<'w, 'c, A: 'static, B: 'static> {
    walk: Walk<'w, 'c, (Column<'w, A>, Column<'w, B>)>,
}

impl Rows<'_> {
    #[inline(always)]
    pub(crate) fn entity(self, world: &World, row: usize) -> Option<EntityId> {
        match self {
            Self::Slots(slots) => slots.get(row).map(|&slot| world.row_entity(slot)),
            Self::Live(ids) | Self::Exact(ids) => ids.get(row).copied(),
        }
    }

    /// Only ids from the caller can be dead.
    #[inline(always)]
    pub(crate) fn is_live(self, world: &World, entity: EntityId) -> bool {
        !matches!(self, Self::Exact(_)) || world.is_alive(entity)
    }
}

/// Where a walk finds one component of its candidates.
enum Place<'w, T: 'static> {
    /// In the current run, by row. Empty when no storage of this type exists.
    Run(&'w [T]),
    /// In a sparse store, by slot.
    Sparse(&'w TypedSparseStorage<T>),
    /// In the table of the entity's archetype. Keeps the column of the last one it met.
    Table { archetype: u32, values: &'w [T] },
}

struct Column<'w, T: 'static> {
    index: usize,
    place: Place<'w, T>,
}

impl<'w, T: 'static> Column<'w, T> {
    /// A column that finds nothing until it is resolved.
    #[inline(always)]
    fn new(index: usize, is_table: bool) -> Self {
        let place = if is_table {
            Place::Table {
                archetype: u32::MAX,
                values: &[],
            }
        } else {
            Place::Run(&[])
        };
        Self { index, place }
    }

    /// Finds the store of a sparse component. Its rows are the run if it is the `driver`.
    fn resolve(&mut self, world: &'w World, driver: Option<usize>) {
        if let Place::Run(values) = &mut self.place {
            match world.typed_sparse_store(self.index) {
                Some(store) if driver == Some(self.index) => *values = store.values(),
                Some(store) => self.place = Place::Sparse(store),
                None => {}
            }
        }
    }
}

#[cold]
#[inline(never)]
fn table_values<T: 'static>(world: &World, archetype: usize, index: usize) -> &[T] {
    world
        .query_table_values(archetype, index)
        .unwrap_or_default()
}

/// Compact type-change key for walks with columns bound before covariant widening. Never 0.
/// Hashing avoids retaining a full [`TypeId`] in the per-poll state.
#[inline(always)]
fn type_key<T: 'static>() -> usize {
    let mut hasher = FnvHasher::new();
    TypeId::of::<T>().hash(&mut hasher);
    hasher.finish() as usize | 1
}

/// The components that a walk reads for each candidate.
trait Columns<'w> {
    type Item;

    fn type_key() -> usize;

    /// The components, the only one twice.
    fn indices(&self) -> [usize; 2];

    fn resolve(&mut self, world: &'w World, driver: Option<usize>);

    /// Moves to the rows of one archetype table that satisfies the plan.
    fn enter(&mut self, world: &'w World, archetype: usize);

    fn get(&mut self, world: &'w World, row: usize, slot: u32) -> Option<Self::Item>;

    /// The rest of the run from `row`, if every component lies in it.
    fn rest(&self, row: usize) -> Option<impl Iterator<Item = Self::Item>>;
}

impl<'w, T: 'static> Columns<'w> for Column<'w, T> {
    type Item = &'w T;

    #[inline(always)]
    fn type_key() -> usize {
        type_key::<T>()
    }

    fn indices(&self) -> [usize; 2] {
        [self.index; 2]
    }

    fn resolve(&mut self, world: &'w World, driver: Option<usize>) {
        Column::resolve(self, world, driver);
    }

    fn enter(&mut self, world: &'w World, archetype: usize) {
        if !matches!(self.place, Place::Sparse(_)) {
            self.place = Place::Run(table_values(world, archetype, self.index));
        }
    }

    #[inline(always)]
    fn get(&mut self, world: &'w World, row: usize, slot: u32) -> Option<&'w T> {
        match &mut self.place {
            Place::Run(values) => values.get(row),
            Place::Sparse(store) => store.at_slot(slot),
            Place::Table { archetype, values } => {
                let (found, row) = world.table_location(slot)?;
                if found != *archetype {
                    *values = table_values(world, found as usize, self.index);
                    *archetype = found;
                }
                values.get(row)
            }
        }
    }

    #[inline(always)]
    fn rest(&self, row: usize) -> Option<impl Iterator<Item = &'w T>> {
        match self.place {
            Place::Run(values) => values.get(row..).map(|values| values.iter()),
            _ => None,
        }
    }
}

impl<'w, A: 'static, B: 'static> Columns<'w> for (Column<'w, A>, Column<'w, B>) {
    type Item = (&'w A, &'w B);

    #[inline(always)]
    fn type_key() -> usize {
        type_key::<(A, B)>()
    }

    fn indices(&self) -> [usize; 2] {
        [self.0.index, self.1.index]
    }

    fn resolve(&mut self, world: &'w World, driver: Option<usize>) {
        self.0.resolve(world, driver);
        self.1.resolve(world, driver);
    }

    fn enter(&mut self, world: &'w World, archetype: usize) {
        self.0.enter(world, archetype);
        self.1.enter(world, archetype);
    }

    #[inline(always)]
    fn get(&mut self, world: &'w World, row: usize, slot: u32) -> Option<Self::Item> {
        Some((self.0.get(world, row, slot)?, self.1.get(world, row, slot)?))
    }

    #[inline(always)]
    fn rest(&self, row: usize) -> Option<impl Iterator<Item = Self::Item>> {
        Some(self.0.rest(row)?.zip(self.1.rest(row)?))
    }
}

/// The tests left for each candidate, and the ticks that can rule out rows of the current run first.
/// Kept together so that a walk with nothing to test does not have to fill them in.
struct Open<'w> {
    settled: Settled<'w>,
    /// Whether a row inside the change window matches.
    only_window: bool,
    ticks: WindowTicks<'w>,
    /// Rows that passed but were not read yet, out of the 32 that end before [`Reading::row`]: bit
    /// i stands for the i-th. Without known ticks, rows are tested in groups of 32.
    passing: u32,
}

/// A traversal in progress: the current run of candidates and the tables still to visit. Holds
/// what does not depend on the component types.
///
/// The first poll finds the candidates. Until then a reading is a few words, which callers can
/// move for nothing; a full one costs them more than visiting some rows. The world stays borrowed
/// in between, so the delay cannot be observed.
pub(crate) struct Reading<'w, 'c> {
    world: &'w World,
    plan: &'w ResolvedPlan,
    window: Window,
    cursor: Option<&'c mut QueryCursor>,
    pending: Option<Source<'w>>,
    /// What each candidate still has to pass, if anything.
    open: Option<Open<'w>>,
    rows: Rows<'w>,
    row: usize,
    archetypes: &'w [usize],
}

/// Where a reading gets its candidates.
#[derive(Clone, Copy)]
enum Source<'w> {
    /// From the driver that the plan names.
    Driver,
    /// Live ids with structural terms already validated; only the change window remains. They come
    /// from a refreshed cache or a strictly preflighted exact-id list, in stored order.
    Listed(&'w [EntityId]),
}

/// A traversal and the components it reads.
struct Walk<'w, 'c, C> {
    reading: Reading<'w, 'c>,
    columns: C,
    /// Type-change key for the resolved columns; 0 for widening-safe slices or a stopped walk.
    bound: usize,
    /// The key of a walk that found its candidates and has no `open`, else 0. One comparison tells
    /// [`Self::next`] that nothing but the components is left to test and that the walk was not
    /// widened.
    ready: usize,
}

impl<'w, 'c> Reading<'w, 'c> {
    #[inline(always)]
    pub(crate) fn new(
        world: &'w World,
        plan: &'w ResolvedPlan,
        window: Window,
        cursor: Option<&'c mut QueryCursor>,
        materialized: Option<&'w [EntityId]>,
    ) -> Self {
        Self {
            world,
            plan,
            window,
            cursor,
            pending: Some(materialized.map_or(Source::Driver, Source::Listed)),
            open: None,
            rows: Rows::Live(&[]),
            row: 0,
            archetypes: &[],
        }
    }

    /// The sparse store whose rows drive a read from `source`.
    fn sparse_driver(&self, source: Source<'_>) -> Option<usize> {
        match (&self.plan.traversal, source) {
            (TraversalSource::Sparse { component_index }, Source::Driver) => Some(*component_index),
            _ => None,
        }
    }

    /// Finds the rows or tables to visit and what they still have to pass, in code that all
    /// component types share. Returns whether there are any. Rows whose components are `covered`
    /// need no test for them.
    #[inline(never)]
    fn find_candidates(&mut self, source: Source<'w>, covered: [usize; 2]) -> bool {
        let (world, plan) = (self.world, self.plan);
        // No row can match the change window of an idle query, which spares it the rest.
        if world.window_is_empty(plan, self.window.0, self.window.1) {
            return false;
        }
        let mut tables = false;
        self.rows = match (source, &plan.traversal) {
            (Source::Listed(ids), _) => Rows::Live(ids),
            (_, TraversalSource::Exact { ids }) => Rows::Exact(ids.ordered()),
            (_, TraversalSource::Sparse { component_index }) => Rows::Slots(
                world
                    .sparse_dense_slots(*component_index)
                    .unwrap_or_default(),
            ),
            (_, TraversalSource::Table { component_index }) => {
                self.archetypes = world.table_archetypes(*component_index).unwrap_or_default();
                tables = true;
                Rows::Slots(&[])
            }
            // Only entity queries have no driver.
            (_, TraversalSource::All) => return false,
        };
        if self.rows.len() == 0 && self.archetypes.is_empty() {
            return false;
        }
        let settled = match source {
            Source::Listed(_) => plan.windowed().then_some(Settled::TERMS),
            Source::Driver => Settled::open(world, plan, covered, tables, true),
        };
        if let Some(settled) = settled {
            self.open = Some(Open {
                only_window: settled.only_window(),
                settled,
                ticks: world.window_ticks(plan, self.rows, None),
                passing: 0,
            });
        }
        true
    }

    /// Moves to the next table with rows and returns its archetype. Without one the walk is
    /// exhausted, which commits its cursor. All component types share this code.
    #[inline(never)]
    fn next_table(&mut self) -> Option<usize> {
        while let Some((&archetype, rest)) = self.archetypes.split_first() {
            let slots = self.world.query_run(archetype, self.plan);
            if slots.is_empty() {
                self.archetypes = self.world.skip_empty_table_prefix(rest);
                continue;
            }
            self.archetypes = rest;
            self.rows = Rows::Slots(slots);
            self.row = 0;
            if let Some(open) = &mut self.open {
                open.ticks = self
                    .world
                    .window_ticks(self.plan, self.rows, Some(archetype));
            }
            return Some(archetype);
        }
        if let Some(cursor) = self.cursor.take() {
            cursor.commit(self.window.1);
        }
        None
    }

    /// The next live row of the current run that passes `open`, if there is anything to pass.
    #[inline(always)]
    fn next_candidate(&mut self) -> Option<(usize, EntityId)> {
        if self.open.is_some() {
            let row = self.next_passing()?;
            return Some((row, self.rows.entity(self.world, row)?));
        }
        loop {
            let row = self.row;
            let entity = self.rows.entity(self.world, row)?;
            self.row = row + 1;
            if self.rows.is_live(self.world, entity) {
                return Some((row, entity));
            }
        }
    }

    /// The next row of the current run that passes `open`.
    #[inline(always)]
    fn next_passing(&mut self) -> Option<usize> {
        let open = self.open.as_mut()?;
        if open.passing == 0 {
            return self.find_passing();
        }
        let row = open.passing.trailing_zeros() as usize;
        open.passing &= open.passing - 1;
        // A stretch of changed rows can end before row 32.
        Some(self.row + row - 32)
    }

    /// [`Self::next_passing`] past the rows that were tested already. Known ticks decide the change
    /// window for a stretch of rows at once. All component types share this code.
    #[inline(never)]
    fn find_passing(&mut self) -> Option<usize> {
        let open = self.open.as_mut()?;
        let (world, rows, plan) = (self.world, self.rows, self.plan);
        if matches!(open.ticks, WindowTicks::Unknown) {
            let settled = &mut open.settled;
            let mut from = self.row;
            let passing = loop {
                if from >= rows.len() {
                    self.row = from;
                    return None;
                }
                let passing = match rows {
                    Rows::Slots(slots) if !plan.windowed() => {
                        settled.passing(world, &slots[from..slots.len().min(from + 32)], plan)
                    }
                    _ => world.matching_rows(rows, from, plan, settled, &self.window),
                };
                if passing != 0 {
                    break passing;
                }
                from += 32;
            };
            self.row = from + 32;
            open.passing = passing & (passing - 1);
            return Some(from + passing.trailing_zeros() as usize);
        }
        loop {
            let row = world.next_in_window(open.ticks, rows, self.row, &self.window);
            if row >= rows.len() {
                return None;
            }
            self.row = row + 1;
            if open.only_window {
                // Changed rows tend to come in stretches. The next ones need no call of their own.
                let more = open.ticks.stretch(self.row, &self.window);
                if more != 0 {
                    open.passing = u32::MAX << (32 - more);
                    self.row += more;
                }
                return Some(row);
            }
            if world.row_passes(rows, row, plan, &mut open.settled) {
                return Some(row);
            }
        }
    }
}

impl<'w, C: Columns<'w>> Walk<'w, '_, C> {
    #[inline(always)]
    fn stop_if_widened(&mut self) {
        if self.bound != 0 && self.bound != C::type_key() {
            self.reading.rows = Rows::Live(&[]);
            self.reading.row = 0;
            self.reading.open = None;
            self.reading.archetypes = &[];
            self.reading.pending = None;
            self.bound = 0;
        }
    }

    /// Reads the next candidate of the current run, or returns `None` at its end. Candidates still
    /// have to pass `open`, and rows without every component yield nothing.
    #[inline(always)]
    fn step(&mut self) -> Option<Option<(EntityId, C::Item)>> {
        let row = self.reading.row;
        let entity = self.reading.rows.entity(self.reading.world, row)?;
        self.reading.row = row + 1;
        if !self.reading.rows.is_live(self.reading.world, entity) {
            return Some(None);
        }
        let item = self.columns.get(self.reading.world, row, entity.slot());
        Some(item.map(|item| (entity, item)))
    }

    /// [`Self::step`] to a candidate that passes `open`.
    #[inline(always)]
    fn step_open(&mut self) -> Option<Option<(EntityId, C::Item)>> {
        let row = self.reading.next_passing()?;
        let world = self.reading.world;
        let entity = self.reading.rows.entity(world, row)?;
        let item = self.columns.get(world, row, entity.slot());
        Some(item.map(|item| (entity, item)))
    }

    /// Finds the candidates on the first call, then moves to the next table with rows. Without one
    /// the walk is exhausted, which commits its cursor.
    #[inline(never)]
    fn next_run(&mut self) -> bool {
        if let Some(source) = self.reading.pending.take() {
            if self.reading.find_candidates(source, self.columns.indices()) {
                let driver = self.reading.sparse_driver(source);
                // Otherwise the column holds the values of the driver already.
                if self.bound != 0 {
                    self.columns.resolve(self.reading.world, driver);
                }
                if self.reading.open.is_none() {
                    self.ready = C::type_key();
                }
                return true;
            }
        }
        // Most walks have one run and no cursor, and end here.
        if self.reading.archetypes.is_empty() && self.reading.cursor.is_none() {
            return false;
        }
        let Some(archetype) = self.reading.next_table() else {
            return false;
        };
        self.columns.enter(self.reading.world, archetype);
        true
    }

    /// Most candidates match when nothing is left to test, so the first is read without entering a
    /// loop: the setup that a loop moves ahead of itself would cost more than the read.
    #[inline(always)]
    fn next(&mut self) -> Option<(EntityId, C::Item)> {
        if self.ready == C::type_key() {
            if let Some(Some(found)) = self.step() {
                return Some(found);
            }
        }
        self.search()
    }

    #[inline(never)]
    fn search(&mut self) -> Option<(EntityId, C::Item)> {
        self.stop_if_widened();
        loop {
            // One read of the components serves tested and plain rows.
            while let Some((row, entity)) = self.reading.next_candidate() {
                let world = self.reading.world;
                if let Some(item) = self.columns.get(world, row, entity.slot()) {
                    return Some((entity, item));
                }
            }
            if !self.next_run() {
                return None;
            }
        }
    }

    /// Internal iteration: the source and columns are settled once per run instead of per row.
    #[inline(always)]
    fn fold<Acc>(mut self, mut acc: Acc, mut f: impl FnMut(Acc, EntityId, C::Item) -> Acc) -> Acc {
        self.stop_if_widened();
        loop {
            if self.reading.open.is_some() {
                // Rows that passed may be left even if every row was tested.
                acc = self.fold_open(acc, &mut f);
            } else if self
                .reading
                .rows
                .entity(self.reading.world, self.reading.row)
                .is_some()
            {
                acc = self.fold_run(acc, &mut f);
            }
            if !self.next_run() {
                return acc;
            }
        }
    }

    /// Rows that need a test have their own function. Next to them, the compiler would decide where
    /// a component lies for every plain row instead of once.
    #[inline(never)]
    fn fold_open<Acc>(
        &mut self,
        mut acc: Acc,
        f: &mut impl FnMut(Acc, EntityId, C::Item) -> Acc,
    ) -> Acc {
        while let Some(tested) = self.step_open() {
            if let Some((entity, item)) = tested {
                acc = f(acc, entity, item);
            }
        }
        acc
    }

    /// Kept apart from [`Self::fold`] so the loops have the registers to themselves.
    #[inline(never)]
    fn fold_run<Acc>(
        &mut self,
        mut acc: Acc,
        f: &mut impl FnMut(Acc, EntityId, C::Item) -> Acc,
    ) -> Acc {
        let (rows, mut row) = (self.reading.rows, self.reading.row);
        if let (Rows::Slots(slots), Some(items)) = (rows, self.columns.rest(row)) {
            for (&slot, item) in slots[row..].iter().zip(items) {
                acc = f(acc, self.reading.world.row_entity(slot), item);
            }
            return acc;
        }
        while let Some(entity) = rows.entity(self.reading.world, row) {
            if rows.is_live(self.reading.world, entity) {
                if let Some(item) = self.columns.get(self.reading.world, row, entity.slot()) {
                    acc = f(acc, entity, item);
                }
            }
            row += 1;
        }
        acc
    }
}

impl<'w, 'c, T: 'static> Query1<'w, 'c, T> {
    /// Fails if a sparse driver does not hold `T`.
    #[inline(always)]
    pub(crate) fn new(reading: Reading<'w, 'c>) -> Result<Self, QueryError> {
        let plan = reading.plan;
        let index = plan.primary_index;
        let mut columns = Column::new(index, plan.primary_is_table);
        let mut bound = type_key::<T>();
        let driver = reading
            .pending
            .and_then(|source| reading.sparse_driver(source));
        if let Some(driver) = driver {
            // This typed slice remains valid under covariance without another registry lookup.
            columns.place = Place::Run(reading.world.sparse_store_by_index(driver)?.values());
            bound = 0;
        }
        Ok(Self {
            walk: Walk {
                reading,
                columns,
                bound,
                ready: 0,
            },
        })
    }
}

impl<'w, T: 'static> Iterator for Query1<'w, '_, T> {
    type Item = (EntityId, &'w T);

    fn next(&mut self) -> Option<Self::Item> {
        self.walk.next()
    }

    fn fold<Acc, F>(self, init: Acc, mut f: F) -> Acc
    where
        F: FnMut(Acc, Self::Item) -> Acc,
    {
        self.walk
            .fold(init, |acc, entity, value| f(acc, (entity, value)))
    }
}

impl<'w, 'c, A: 'static, B: 'static> Query2<'w, 'c, A, B> {
    #[inline(always)]
    pub(crate) fn new(
        reading: Reading<'w, 'c>,
        second_index: usize,
        second_is_table: bool,
    ) -> Self {
        let plan = reading.plan;
        let columns = (
            Column::new(plan.primary_index, plan.primary_is_table),
            Column::new(second_index, second_is_table),
        );
        Self {
            walk: Walk {
                reading,
                columns,
                bound: type_key::<(A, B)>(),
                ready: 0,
            },
        }
    }
}

impl<'w, A: 'static, B: 'static> Iterator for Query2<'w, '_, A, B> {
    type Item = (EntityId, &'w A, &'w B);

    fn next(&mut self) -> Option<Self::Item> {
        let (entity, (first, second)) = self.walk.next()?;
        Some((entity, first, second))
    }

    fn fold<Acc, F>(self, init: Acc, mut f: F) -> Acc
    where
        F: FnMut(Acc, Self::Item) -> Acc,
    {
        self.walk.fold(init, |acc, entity, (first, second)| {
            f(acc, (entity, first, second))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::query::{ExactIdPolicy, QueryParams, QuerySpec};
    use crate::time::ChangeTick;
    use crate::world::query::plan::Term;
    use crate::world::WorldBuilder;

    #[derive(Clone, Copy)]
    struct Pos(i32);

    #[derive(Clone, Copy)]
    struct Vel(#[allow(dead_code)] i32);

    fn sparse_world() -> crate::world::World {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Pos>(ComponentOptions::sparse())
            .expect("pos");
        builder
            .register_component::<Vel>(ComponentOptions::sparse())
            .expect("vel");
        builder.build().expect("build")
    }

    fn reading<'w>(
        world: &'w World,
        plan: &'w ResolvedPlan,
        since: ChangeTick,
        materialized: Option<&'w [EntityId]>,
    ) -> Reading<'w, 'static> {
        let window = (since, world.change_tick());
        Reading::new(world, plan, window, None, materialized)
    }

    fn plan(traversal: TraversalSource) -> ResolvedPlan {
        ResolvedPlan {
            fingerprint: 1,
            primary_index: 0,
            primary_is_table: false,
            traversal,
            terms: alloc::vec![Term {
                index: 0,
                table: false,
                wanted: true
            }],
            added_indices: alloc::vec![],
            changed_indices: alloc::vec![],
            exact_id_policy: None,
        }
    }

    #[test]
    fn plans_without_a_typed_driver_yield_nothing() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("entity");
        world.insert(entity, Pos(1)).expect("pos");
        world.insert(entity, Vel(1)).expect("vel");
        let unknown = TraversalSource::Sparse {
            component_index: 99,
        };
        for traversal in [unknown, TraversalSource::All] {
            let plan = plan(traversal);
            let reading = reading(&world, &plan, ChangeTick::ZERO, None);
            assert_eq!(Query2::<Pos, Vel>::new(reading, 1, false).count(), 0);
        }
    }

    #[test]
    fn query2_iterator_skips_entities_missing_second_component() {
        let mut world = sparse_world();
        let partial = world.spawn().expect("partial");
        let matched = world.spawn().expect("matched");
        world.insert(partial, Pos(1)).expect("partial");
        world.insert(matched, Pos(2)).expect("matched pos");
        world.insert(matched, Vel(9)).expect("matched vel");
        let plan = plan(TraversalSource::Sparse { component_index: 0 });
        let reading = reading(&world, &plan, ChangeTick::ZERO, None);
        let mut iter = Query2::<Pos, Vel>::new(reading, 1, false);
        assert_eq!(iter.next().map(|(_, pos, _)| pos.0), Some(2));
        assert!(iter.next().is_none());
    }

    #[test]
    fn query1_source_covered_path_applies_remaining_filters() {
        let mut world = sparse_world();
        let partial = world.spawn().expect("partial");
        let matched = world.spawn().expect("matched");
        world.insert(partial, Pos(1)).expect("partial pos");
        world.insert(partial, Vel(3)).expect("partial vel");
        world.insert(matched, Pos(2)).expect("matched pos");
        let mut iter = world
            .query::<Pos>(&QuerySpec::new().without::<Vel>(), QueryParams::new())
            .expect("query1");

        assert_eq!(
            iter.next().map(|(entity, pos)| (entity, pos.0)),
            Some((matched, 2))
        );
        assert!(iter.next().is_none());
    }

    #[test]
    fn exact_query1_skips_ids_missing_the_component() {
        let mut world = sparse_world();
        let missing = world.spawn().expect("missing");
        let matched = world.spawn().expect("matched");
        world.insert(matched, Pos(4)).expect("matched pos");
        let spec = QuerySpec::new().exact_ids(
            alloc::vec![missing, matched],
            ExactIdPolicy::SkipUnavailable,
        );
        let values: alloc::vec::Vec<_> = world
            .query::<Pos>(&spec, QueryParams::new())
            .expect("query")
            .map(|(_, pos)| pos.0)
            .collect();
        assert_eq!(values, alloc::vec![4]);
    }

    #[test]
    fn cached_query1_applies_temporal_filter_on_valid_membership() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("entity");
        world.insert(entity, Pos(1)).expect("pos");
        let since = world.change_tick();
        world.get_mut::<Pos>(entity).expect("get").expect("pos").0 = 2;
        let spec = QuerySpec::new().changed::<Pos>();
        let cache = world.build_query_cache::<Pos>(spec.clone()).expect("cache");

        assert_eq!(
            world
                .query::<Pos>(
                    &spec,
                    QueryParams::new().since(since).membership_cache(&cache),
                )
                .expect("cached query")
                .count(),
            1
        );
    }

    #[test]
    fn materialized_query1_skips_ids_missing_the_component() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("entity");
        let missing = world.spawn().expect("missing");
        world.insert(entity, Pos(7)).expect("pos");
        let plan = plan(TraversalSource::Sparse { component_index: 0 });
        let ids = [missing, entity];
        let reading = reading(&world, &plan, ChangeTick::ZERO, Some(&ids));
        let mut rows = Query1::<Pos>::new(reading).expect("rows");
        assert_eq!(
            rows.next().map(|(id, value)| (id, value.0)),
            Some((entity, 7))
        );
        assert!(rows.next().is_none());
    }

    #[test]
    fn empty_driver_commits_only_on_exhaustion() {
        let mut world = sparse_world();
        let entity = world.spawn().unwrap();
        world.insert(entity, Pos(1)).unwrap();
        let spec = QuerySpec::new().changed::<Pos>();
        let mut cursor = QueryCursor::from_spec2_start::<Pos, Vel>(&mut world, &spec).unwrap();
        let before = cursor.since();
        let now = world.change_tick();
        assert!(now > before);
        {
            let _unpolled = world
                .query2::<Pos, Vel>(&spec, QueryParams::new().cursor(&mut cursor))
                .unwrap();
        }
        assert_eq!(cursor.since(), before);
        let count = world
            .query2::<Pos, Vel>(&spec, QueryParams::new().cursor(&mut cursor))
            .unwrap()
            .count();
        assert_eq!(count, 0);
        assert_eq!(cursor.since(), now);
    }

    #[test]
    fn exhausted_typed_iterators_commit_their_cursors_and_drop_done() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("entity");
        world.insert(entity, Pos(1)).expect("pos");
        world.insert(entity, Vel(2)).expect("vel");

        let q1_spec = QuerySpec::new().changed::<Pos>();
        let mut q1_cursor = crate::query::QueryCursor::from_spec_start::<Pos>(&mut world, &q1_spec)
            .expect("Q1 cursor");
        let q1_before = q1_cursor.since();
        {
            let mut query = world
                .query::<Pos>(&q1_spec, QueryParams::new().cursor(&mut q1_cursor))
                .expect("Q1");
            assert!(query.next().is_some());
            assert!(query.next().is_none());
        }
        assert!(q1_cursor.since() > q1_before);

        let q2_spec = QuerySpec::new().changed::<Pos>();
        let mut q2_cursor =
            crate::query::QueryCursor::from_spec2_start::<Pos, Vel>(&mut world, &q2_spec)
                .expect("Q2 cursor");
        let q2_before = q2_cursor.since();
        {
            let mut query = world
                .query2::<Pos, Vel>(&q2_spec, QueryParams::new().cursor(&mut q2_cursor))
                .expect("Q2");
            assert!(query.next().is_some());
            assert!(query.next().is_none());
        }
        assert!(q2_cursor.since() > q2_before);

        let mut partial_cursor =
            crate::query::QueryCursor::from_spec2_start::<Pos, Vel>(&mut world, &q2_spec)
                .expect("partial Q2 cursor");
        let partial_before = partial_cursor.since();
        {
            let mut query = world
                .query2::<Pos, Vel>(&q2_spec, QueryParams::new().cursor(&mut partial_cursor))
                .expect("partial Q2");
            assert!(query.next().is_some());
        }
        assert_eq!(partial_cursor.since(), partial_before);
    }

    #[test]
    fn materialized_query2_applies_the_change_window_of_its_plan() {
        let mut world = sparse_world();
        let old = world.spawn().expect("old");
        let changed = world.spawn().expect("changed");
        for entity in [old, changed] {
            world.insert(entity, Pos(1)).expect("pos");
            world.insert(entity, Vel(2)).expect("vel");
        }
        let missing_primary = world.spawn().expect("missing primary");
        world.insert(missing_primary, Vel(4)).expect("vel only");
        let since = world.change_tick();
        world.get_mut::<Pos>(changed).expect("get").expect("pos").0 = 3;
        let mut plan = plan(TraversalSource::Sparse { component_index: 0 });

        let ids = [old, missing_primary, changed];
        for (changed_indices, expected) in [
            (alloc::vec![0], &[changed][..]),
            (alloc::vec![], &[old, changed][..]),
        ] {
            plan.changed_indices = changed_indices;
            let reading = reading(&world, &plan, since, Some(&ids));
            let rows = Query2::<Pos, Vel>::new(reading, 1, false);
            assert!(rows.map(|(id, _, _)| id).eq(expected.iter().copied()));
        }
    }
}
