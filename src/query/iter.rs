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
use crate::time::ChangeTick;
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
    fn new(reading: &Reading<'w, '_>, index: usize, is_table: bool, empty: bool) -> Self {
        let place = if empty {
            Place::Run(&[])
        } else if is_table {
            Place::Table {
                archetype: u32::MAX,
                values: &[],
            }
        } else {
            match reading.world.typed_sparse_store(index) {
                Some(store) if reading.sparse_driver() == Some(index) => Place::Run(store.values()),
                Some(store) => Place::Sparse(store),
                None => Place::Run(&[]),
            }
        };
        Self { index, place }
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
    /// Rows that passed but were not read yet. Without known ticks, rows are tested in groups of
    /// 32: bit i stands for row i of the group that ends before [`Walk::row`].
    passing: u32,
}

/// A traversal in progress: the current run of candidates and the tables still to visit.
struct Walk<'w, 'c, C> {
    world: &'w World,
    plan: &'w ResolvedPlan,
    window: Window,
    cursor: Option<&'c mut QueryCursor>,
    /// What each candidate still has to pass, if anything.
    open: Option<Open<'w>>,
    rows: Rows<'w>,
    row: usize,
    archetypes: &'w [usize],
    columns: C,
    /// Type-change key for the resolved columns; 0 for widening-safe slices or a stopped walk.
    bound: usize,
    /// The key of a walk without `open`, else 0. One comparison tells [`Self::next`] that nothing
    /// but the components is left to test and that the walk was not widened.
    ready: usize,
}

/// The parts of a read that do not depend on its component types.
pub(crate) struct Reading<'w, 'c> {
    pub world: &'w World,
    pub plan: &'w ResolvedPlan,
    pub since: ChangeTick,
    pub captured_now: ChangeTick,
    pub cursor: Option<&'c mut QueryCursor>,
    /// Live ids with structural terms already validated; only the change window remains.
    /// May borrow a refreshed cache or a strictly preflighted exact-id list, in stored order.
    pub materialized: Option<&'w [EntityId]>,
    pub table_archetypes: Option<&'w [usize]>,
}

impl<'w, 'c> Reading<'w, 'c> {
    /// Whether no row can match the change window, which spares an idle query its setup.
    #[inline]
    fn empty_window(&self) -> bool {
        self.plan.windowed()
            && self
                .world
                .window_is_empty(self.plan, self.since, self.captured_now)
    }

    /// The sparse store whose rows drive this read.
    fn sparse_driver(&self) -> Option<usize> {
        match self.plan.traversal {
            TraversalSource::Sparse { component_index } if self.materialized.is_none() => {
                Some(component_index)
            }
            _ => None,
        }
    }

    /// Resolve the driver before binding columns. Even an empty walk keeps its cursor until polled.
    fn walk<C: Columns<'w>>(
        self,
        covered: [usize; 2],
        columns: impl FnOnce(&Self, bool) -> C,
    ) -> Result<Walk<'w, 'c, C>, QueryError> {
        let Self { world, plan, .. } = self;
        let (rows, open, empty) = if self.empty_window() {
            (Rows::Live(&[]), None, true)
        } else if let Some(ids) = self.materialized {
            let open = plan.windowed().then_some(Settled::TERMS);
            (Rows::Live(ids), open, ids.is_empty())
        } else {
            let (rows, tables, empty) = match &plan.traversal {
                TraversalSource::All => {
                    return Err(QueryError::WrongQuery {
                        detail: "entity-only plan cannot back a typed query".into(),
                    })
                }
                TraversalSource::Sparse { component_index } => {
                    let slots = world.sparse_dense_slots(*component_index).ok_or_else(|| {
                        QueryError::WrongStorageKind {
                            name: alloc::format!("component {component_index}"),
                        }
                    })?;
                    (Rows::Slots(slots), false, slots.is_empty())
                }
                TraversalSource::Table { .. } => {
                    let tables = self.table_archetypes.unwrap_or_default();
                    (Rows::Slots(&[]), true, tables.is_empty())
                }
                TraversalSource::Exact { ids } => {
                    let ids = ids.ordered();
                    (Rows::Exact(ids), false, ids.is_empty())
                }
            };
            let open = if empty {
                None
            } else {
                Settled::open(world, plan, covered, tables, true)
            };
            (rows, open, empty)
        };
        let columns = columns(&self, empty);
        let archetypes = self.table_archetypes.filter(|_| !empty);
        let open = open.map(|settled| Open {
            only_window: settled.only_window(),
            settled,
            ticks: world.window_ticks(plan, rows, None),
            passing: 0,
        });
        let ready = if open.is_none() { C::type_key() } else { 0 };
        Ok(Walk {
            world,
            plan,
            window: (self.since, self.captured_now),
            cursor: self.cursor,
            open,
            rows,
            row: 0,
            archetypes: archetypes.unwrap_or_default(),
            columns,
            bound: C::type_key(),
            ready,
        })
    }
}

impl<'w, C: Columns<'w>> Walk<'w, '_, C> {
    #[inline(always)]
    fn stop_if_widened(&mut self) {
        if self.bound != 0 && self.bound != C::type_key() {
            self.rows = Rows::Live(&[]);
            self.row = 0;
            self.open = None;
            self.archetypes = &[];
            self.bound = 0;
        }
    }

    /// Reads the next candidate of the current run, or returns `None` at its end. Candidates still
    /// have to pass `open`, and rows without every component yield nothing.
    #[inline(always)]
    fn step(&mut self) -> Option<Option<(EntityId, C::Item)>> {
        let row = self.row;
        let entity = self.rows.entity(self.world, row)?;
        self.row = row + 1;
        if !self.rows.is_live(self.world, entity) {
            return Some(None);
        }
        let item = self.columns.get(self.world, row, entity.slot());
        Some(item.map(|item| (entity, item)))
    }

    /// [`Self::step`] to a candidate that passes `open`. Known ticks decide the change window for a
    /// stretch of rows at once.
    #[inline(always)]
    fn step_open(&mut self) -> Option<Option<(EntityId, C::Item)>> {
        let open = self.open.as_mut()?;
        let (world, rows, plan) = (self.world, self.rows, self.plan);
        let row = if matches!(open.ticks, WindowTicks::Unknown) {
            while open.passing == 0 {
                if self.row >= rows.len() {
                    return None;
                }
                let settled = &mut open.settled;
                open.passing = world.matching_rows(rows, self.row, plan, settled, &self.window);
                self.row += 32;
            }
            let row = open.passing.trailing_zeros() as usize;
            open.passing &= open.passing - 1;
            self.row - 32 + row
        } else {
            let row = world.next_in_window(open.ticks, rows, self.row, &self.window);
            if row >= rows.len() {
                return None;
            }
            self.row = row + 1;
            if !open.only_window && !world.row_passes(rows, row, plan, &mut open.settled) {
                return Some(None);
            }
            row
        };
        let entity = rows.entity(world, row)?;
        let item = self.columns.get(world, row, entity.slot());
        Some(item.map(|item| (entity, item)))
    }

    /// Moves to the next table with rows. Without one the walk is exhausted, which commits its
    /// cursor.
    #[inline(never)]
    fn next_run(&mut self) -> bool {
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
            self.columns.enter(self.world, archetype);
            return true;
        }
        if let Some(cursor) = self.cursor.take() {
            cursor.commit(self.window.1);
        }
        false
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
            if self.open.is_some() {
                while let Some(tested) = self.step_open() {
                    if tested.is_some() {
                        return tested;
                    }
                }
            } else {
                while let Some(tested) = self.step() {
                    if tested.is_some() {
                        return tested;
                    }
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
            if self.open.is_some() {
                // Rows that passed may be left even if every row was tested.
                acc = self.fold_open(acc, &mut f);
            } else if self.rows.entity(self.world, self.row).is_some() {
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
        let (rows, mut row) = (self.rows, self.row);
        if let (Rows::Slots(slots), Some(items)) = (rows, self.columns.rest(row)) {
            for (&slot, item) in slots[row..].iter().zip(items) {
                acc = f(acc, self.world.row_entity(slot), item);
            }
            return acc;
        }
        while let Some(entity) = rows.entity(self.world, row) {
            if rows.is_live(self.world, entity) {
                if let Some(item) = self.columns.get(self.world, row, entity.slot()) {
                    acc = f(acc, entity, item);
                }
            }
            row += 1;
        }
        acc
    }
}

impl<'w, 'c, T: 'static> Query1<'w, 'c, T> {
    pub(crate) fn new(reading: Reading<'w, 'c>) -> Result<Self, QueryError> {
        let (world, plan) = (reading.world, reading.plan);
        let driver = reading.sparse_driver();
        let index = plan.primary_index;
        let store = driver
            .map(|i| world.sparse_store_by_index::<T>(i))
            .transpose()?;
        let mut walk = reading.walk([index; 2], |reading, empty| match store {
            Some(store) => Column {
                index,
                place: Place::Run(store.values()),
            },
            None => Column::new(reading, index, plan.primary_is_table, empty),
        })?;
        if driver.is_some() {
            // This typed slice remains valid under covariance without another registry lookup.
            walk.bound = 0;
        }
        Ok(Self { walk })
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
    pub(crate) fn new(
        reading: Reading<'w, 'c>,
        second_index: usize,
        second_is_table: bool,
    ) -> Result<Self, QueryError> {
        let plan = reading.plan;
        let walk = reading.walk([plan.primary_index, second_index], |reading, empty| {
            let first = Column::new(reading, plan.primary_index, plan.primary_is_table, empty);
            let second = Column::new(reading, second_index, second_is_table, empty);
            (first, second)
        })?;
        Ok(Self { walk })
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
        Reading {
            world,
            plan,
            since,
            captured_now: world.change_tick(),
            cursor: None,
            materialized,
            table_archetypes: None,
        }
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
    fn query2_rejects_plans_without_a_typed_driver() {
        let world = sparse_world();
        let unknown = plan(TraversalSource::Sparse {
            component_index: 99,
        });
        assert!(matches!(
            Query2::<Pos, Vel>::new(reading(&world, &unknown, ChangeTick::ZERO, None), 1, false),
            Err(QueryError::WrongStorageKind { .. })
        ));
        let all = plan(TraversalSource::All);
        assert!(matches!(
            Query2::<Pos, Vel>::new(reading(&world, &all, ChangeTick::ZERO, None), 1, false),
            Err(QueryError::WrongQuery { .. })
        ));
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
        let mut iter =
            Query2::<Pos, Vel>::new(reading(&world, &plan, ChangeTick::ZERO, None), 1, false)
                .expect("query2");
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
            let rows = Query2::<Pos, Vel>::new(reading, 1, false).expect("rows");
            assert!(rows.map(|(id, _, _)| id).eq(expected.iter().copied()));
        }
    }
}
