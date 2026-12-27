//! Structural and temporal entity matching for resolved query plans.

use crate::entity::EntityId;
use crate::query::{ExactIdPolicy, QueryError};
use crate::storage::{StoreBits, StoreFilter, StoreTest};
use crate::time::ChangeTick;
use crate::world::World;

use super::plan::{ResolvedPlan, Term, TraversalSource};

/// Change window `(since, now]` for a plan's added/changed filters.
pub(crate) type Window = (ChangeTick, ChangeTick);

/// Candidates of one run, in the order they are visited.
#[derive(Clone, Copy)]
pub(crate) enum Rows<'w> {
    /// Rows of one table or sparse store, whose entities are live.
    Slots(&'w [u32]),
    /// Materialized ids, known to be live.
    Live(&'w [EntityId]),
    /// Ids from the caller.
    Exact(&'w [EntityId]),
}

#[inline(always)]
fn inside(tick: u64, (since, captured_now): &Window) -> bool {
    tick > since.raw() && tick <= captured_now.raw()
}

/// Where a run finds the tick that decides its plan's change window.
#[derive(Clone, Copy)]
pub(crate) enum WindowTicks<'w> {
    /// Each row needs the full temporal test, if any.
    Unknown,
    /// By row of the run.
    Run(&'w [u64]),
    /// By row of a sparse store, which the entity slot leads to.
    Sparse(&'w [u32], &'w [u64]),
    /// In the added or changed column of a component, in the table of the entity's archetype.
    Table { index: u32, added: bool },
}

/// Matching rows of a run: bit i denotes row `end - 32 + i`. No bits are left at the end of a run.
#[derive(Clone, Copy)]
pub(crate) struct Matches {
    pub end: usize,
    pub rows: u32,
}

impl Matches {
    /// Before the first row of a run.
    pub(crate) const NONE: Self = Self { end: 0, rows: 0 };

    #[inline(always)]
    pub(crate) fn pop(&mut self) -> Option<usize> {
        if self.rows == 0 {
            return None;
        }
        let row = self.rows.trailing_zeros() as usize;
        self.rows &= self.rows - 1;
        Some(self.end + row - 32)
    }

    /// Drops the rows whose slots do not satisfy the open structural terms.
    fn retain(
        &mut self,
        settled: &mut Settled<'_>,
        world: &World,
        slots: &[u32],
        plan: &ResolvedPlan,
    ) {
        let skipped = self.rows.trailing_zeros();
        let first = self.end + skipped as usize - 32;
        let passing = settled.passing(world, &slots[first..self.end], plan);
        self.rows &= passing << skipped;
    }
}

/// Which of up to 32 ticks are at most `width` newer than `since`, from bit 0.
#[inline(always)]
fn newer_rows(ticks: &[u64], since: u64, width: u64) -> u32 {
    let last_first = ticks.iter().rev();
    last_first.fold(0, |rows, &tick| {
        rows << 1 | u32::from(tick.wrapping_sub(since).wrapping_sub(1) < width)
    })
}

/// Finds the next rows with a tick in the window, a few at a time while there is none.
#[inline(never)]
fn next_newer(ticks: &[u64], from: usize, (since, now): &Window) -> Matches {
    const GROUP: usize = 8;
    let (since, width) = (since.raw(), now.raw().saturating_sub(since.raw()));
    let mut end = from;
    while let Some(group) = ticks.get(end..end + GROUP) {
        end += GROUP;
        if group.iter().all(|&tick| tick <= since) {
            continue;
        }
        let rows = newer_rows(group, since, width);
        // Rows often change together, as in a pass over all of them.
        if rows == u32::MAX >> (32 - GROUP) {
            if let Some(more) = ticks.get(end..end + 32 - GROUP) {
                let rows = rows | newer_rows(more, since, width) << GROUP;
                return Matches {
                    end: end + 32 - GROUP,
                    rows,
                };
            }
        }
        if rows != 0 {
            return Matches {
                end,
                rows: rows << (32 - GROUP),
            };
        }
    }
    let rest = ticks.get(end..).unwrap_or_default();
    let rows = newer_rows(rest, since, width).checked_shl(32 - rest.len() as u32);
    Matches {
        end: end + rest.len(),
        rows: rows.unwrap_or(0),
    }
}

impl World {
    /// Finds the ticks for the only added/changed filter of a plan. `archetype` is the table whose
    /// rows are visited, if any.
    pub(crate) fn window_ticks(
        &self,
        plan: &ResolvedPlan,
        rows: Rows<'_>,
        archetype: Option<usize>,
    ) -> WindowTicks<'_> {
        let (index, added) = match (&plan.added_indices[..], &plan.changed_indices[..]) {
            (&[index], []) => (index, true),
            ([], &[index]) => (index, false),
            _ => return WindowTicks::Unknown,
        };
        if matches!(rows, Rows::Exact(_)) {
            return WindowTicks::Unknown;
        }
        let component = index as u32;
        match (self.registry.entry_is_table(index), archetype) {
            (true, Some(at)) => WindowTicks::Run(self.archetypes.run_ticks(at, component, added)),
            (true, None) => WindowTicks::Table {
                index: component,
                added,
            },
            (false, _) => {
                let (by_slot, ticks) = self.sparse_stores[index].ticks(added);
                let drives = matches!(plan.traversal, TraversalSource::Sparse { component_index } if component_index == index);
                match (rows, self.sparse_dense_slots(index)) {
                    // Entities that got both components together lie in the same order, which is
                    // cheaper to compare than to find the tick of each row.
                    (Rows::Slots(slots), Some(own)) if drives || own.starts_with(slots) => {
                        WindowTicks::Run(&ticks[..slots.len()])
                    }
                    _ => WindowTicks::Sparse(by_slot, ticks),
                }
            }
        }
    }

    /// Finds the next rows at or after `from` with a tick in the window, which must be known.
    #[inline(always)]
    pub(crate) fn next_in_window(
        &self,
        ticks: WindowTicks<'_>,
        rows: Rows<'_>,
        from: usize,
        window: &Window,
    ) -> Matches {
        match ticks {
            WindowTicks::Run(ticks) => next_newer(ticks, from, window),
            _ => self.search_window(ticks, rows, from, window),
        }
    }

    #[inline(never)]
    fn search_window(
        &self,
        ticks: WindowTicks<'_>,
        rows: Rows<'_>,
        from: usize,
        window: &Window,
    ) -> Matches {
        let inside = |&tick: &u64| inside(tick, window);
        let skipped = match ticks {
            WindowTicks::Unknown | WindowTicks::Run(_) => None,
            WindowTicks::Sparse(by_slot, ticks) => rows.find(from, |slot| {
                // An absent row is past the end of the ticks.
                let row = by_slot.get(slot as usize);
                row.and_then(|&row| ticks.get(row as usize))
                    .is_some_and(inside)
            }),
            WindowTicks::Table { index, added } => {
                let mut run = (u32::MAX, &[][..]);
                rows.find(from, |slot| {
                    let Some((archetype, row)) = self.table_location(slot) else {
                        return false;
                    };
                    if archetype != run.0 {
                        let ticks = self.archetypes.run_ticks(archetype as usize, index, added);
                        run = (archetype, ticks);
                    }
                    run.1.get(row).is_some_and(inside)
                })
            }
        };
        let end = skipped.map_or(rows.len(), |skipped| from + skipped + 1);
        Matches {
            end,
            rows: u32::from(skipped.is_some()) << 31,
        }
    }

    /// Finds the next rows at or after `from` in the window that also satisfy the open terms.
    /// The terms of listed ids are settled.
    #[inline(always)]
    pub(crate) fn next_matching(
        &self,
        ticks: WindowTicks<'_>,
        rows: Rows<'_>,
        from: usize,
        window: &Window,
        plan: &ResolvedPlan,
        mut settled: Option<&mut Settled<'_>>,
    ) -> Matches {
        let mut from = from;
        loop {
            let mut found = self.next_in_window(ticks, rows, from, window);
            if found.rows == 0 {
                return found;
            }
            if let (Some(settled), Rows::Slots(slots)) = (&mut settled, rows) {
                found.retain(settled, self, slots, plan);
            }
            if found.rows != 0 {
                return found;
            }
            from = found.end;
        }
    }
}

impl World {
    /// Matching-row mask for up to 32 candidates: bit i denotes row `from + i`.
    #[inline(never)]
    pub(crate) fn matching_rows(
        &self,
        rows: Rows<'_>,
        from: usize,
        plan: &ResolvedPlan,
        settled: &mut Settled<'_>,
        window: &Window,
    ) -> u32 {
        let window = plan.windowed().then_some(*window);
        (0..32).fold(0, |passing, at| {
            let matches = rows.entity(self, from + at).is_some_and(|entity| {
                rows.is_live(self, entity) && row_matches(self, entity, plan, settled, window)
            });
            passing | u32::from(matches) << at
        })
    }
}

impl Rows<'_> {
    pub(crate) fn len(self) -> usize {
        match self {
            Self::Slots(slots) => slots.len(),
            Self::Live(ids) | Self::Exact(ids) => ids.len(),
        }
    }

    /// Rows skipped from `from` to the first slot that passes.
    #[inline(always)]
    fn find(self, from: usize, mut passes: impl FnMut(u32) -> bool) -> Option<usize> {
        match self {
            Self::Slots(slots) => slots.get(from..)?.iter().position(|&slot| passes(slot)),
            Self::Live(ids) | Self::Exact(ids) => {
                ids.get(from..)?.iter().position(|id| passes(id.slot()))
            }
        }
    }
}

/// How the structural terms of a plan are decided for the rows of one traversal.
#[derive(Clone, Copy)]
pub(crate) struct Settled<'w> {
    /// Required components present on every row, or fetched right after the filter.
    covered: [u32; 2],
    /// Rows come from archetypes that already satisfy every table term.
    tables: bool,
    /// `stores` decides every sparse term.
    masked: bool,
    /// Sparse terms that are decided together.
    stores: StoreFilter<'w>,
    /// Cached archetype, or `NO_TABLE` for an entity without table components.
    last: u32,
    /// Whether the cached archetype satisfies the remaining table terms.
    admitted: bool,
}

/// Structural test for mutation callbacks that need mutable access to the allocator.
/// Stores masks rather than borrowing the allocator's membership bits.
#[derive(Clone, Copy)]
pub(crate) struct RowTest<'p> {
    stores: StoreTest,
    /// All terms of the plan, if some open ones lie outside the word of `stores`.
    others: &'p [Term],
    covered: [u32; 2],
}

impl RowTest<'_> {
    pub(crate) const ANY: Self = Self {
        stores: StoreTest::ANY,
        others: &[],
        covered: [u32::MAX; 2],
    };

    #[inline(always)]
    pub(crate) fn is_any(&self) -> bool {
        self.stores.is_any()
    }

    /// Matching-row mask for up to 32 slots, as in [`StoreFilter::passing`].
    #[inline(never)]
    pub(crate) fn passing(&self, bits: &StoreBits, slots: &[u32]) -> u32 {
        let rows = self.stores.passing(bits, slots);
        if rows == 0 || self.others.is_empty() {
            return rows;
        }
        let word = self.stores.word;
        pass_others(rows, bits, slots, self.others, word, self.covered)
    }
}

/// Narrows `rows` down by the open sparse terms outside `tested`, the word that decided them.
#[cold]
#[inline(never)]
fn pass_others(
    mut rows: u32,
    bits: &StoreBits,
    slots: &[u32],
    terms: &[Term],
    tested: usize,
    covered: [u32; 2],
) -> u32 {
    for term in terms {
        let (word, mask) = StoreBits::place(term.index as usize);
        if word != tested && !term.table && !covers(covered, term) {
            let wanted = if term.wanted { mask } else { 0 };
            let test = StoreTest { word, mask, wanted };
            rows &= test.passing(bits, slots);
        }
    }
    rows
}

/// Structural predicates not guaranteed by the driver or column lookups.
struct OpenTerms {
    stores: StoreTest,
    /// True when `stores` covers all remaining sparse terms.
    masked: bool,
    /// Whether any table terms remain unsettled.
    tables: bool,
    /// Whether an unsettled table term requires a component.
    wanted_table: bool,
}

impl OpenTerms {
    /// Splits the open terms into one store test and what it cannot decide.
    #[inline]
    fn sort(plan: &ResolvedPlan, covered: [u32; 2], tables: bool) -> Self {
        let mut open = Self {
            stores: StoreTest::ANY,
            masked: true,
            tables: false,
            wanted_table: false,
        };
        for term in &plan.terms {
            if settles(term, covered, tables) {
                continue;
            }
            if term.table {
                open.tables = true;
                open.wanted_table |= term.wanted;
                continue;
            }
            let (word, bit) = StoreBits::place(term.index as usize);
            // The first open sparse term picks the word that the mask tests.
            if open.stores.is_any() {
                open.stores.word = word;
            }
            if word == open.stores.word {
                open.stores.mask |= bit;
                open.stores.wanted |= if term.wanted { bit } else { 0 };
            } else {
                open.masked = false;
            }
        }
        open
    }
}

/// Stands for the archetype of an entity without table components.
const NO_TABLE: u32 = u32::MAX;

impl<'w> Settled<'w> {
    const NOTHING: Self = Self {
        covered: [u32::MAX; 2],
        tables: false,
        masked: false,
        stores: StoreFilter::ANY,
        last: NO_TABLE,
        admitted: true,
    };

    /// For IDs that passed every structural term during collection.
    pub(crate) const TERMS: Self = Self {
        tables: true,
        masked: true,
        ..Self::NOTHING
    };

    /// Check all structural terms when the source list guarantees no component membership.
    pub(crate) fn unvouched(world: &'w World, plan: &ResolvedPlan) -> Self {
        Self::new(world, plan, [u32::MAX; 2], false)
    }

    /// Remaining predicate state, or `None` when only covered component fetches remain.
    /// `tables` requires prefiltered archetypes; `temporal` enables the plan's change-window checks.
    #[inline(always)]
    pub(crate) fn open(
        world: &'w World,
        plan: &ResolvedPlan,
        covered: [usize; 2],
        tables: bool,
        temporal: bool,
    ) -> Option<Self> {
        let covered = covered.map(|index| index as u32);
        if settles_all(plan, covered, tables) {
            return (temporal && plan.windowed()).then_some(Self::TERMS);
        }
        Some(Self::new(world, plan, covered, tables))
    }

    /// Builds a mutation row test when no temporal or unsettled table predicates remain.
    /// Sparse terms may span multiple membership words.
    pub(crate) fn row_test(
        plan: &ResolvedPlan,
        covered: [usize; 2],
        tables: bool,
    ) -> Option<RowTest<'_>> {
        if plan.windowed() {
            return None;
        }
        let covered = covered.map(|index| index as u32);
        if settles_all(plan, covered, tables) {
            return Some(RowTest::ANY);
        }
        let open = OpenTerms::sort(plan, covered, tables);
        let test = RowTest {
            stores: open.stores,
            others: if open.masked { &[] } else { &plan.terms },
            covered,
        };
        (!open.tables).then_some(test)
    }

    /// Whether every structural term is settled, leaving only the change window to test.
    pub(crate) fn only_window(&self) -> bool {
        self.tables && self.masked && self.stores.is_any()
    }

    /// The mask, if it decides every open sparse term.
    pub(crate) fn mask(&self) -> Option<StoreFilter<'w>> {
        self.masked.then_some(self.stores)
    }

    pub(crate) fn tables_open(&self) -> bool {
        !self.tables
    }

    #[inline(never)]
    fn new(world: &'w World, plan: &ResolvedPlan, covered: [u32; 2], tables: bool) -> Self {
        let open = OpenTerms::sort(plan, covered, tables);
        Self {
            covered,
            tables: !open.tables,
            masked: open.masked,
            stores: open.stores.bind(world.allocator.stores()),
            last: NO_TABLE,
            admitted: !open.wanted_table,
        }
    }

    /// Tests remaining structural terms for a live slot; covered components are assumed present.
    #[inline(always)]
    pub(crate) fn passes(&mut self, world: &World, slot: u32, plan: &ResolvedPlan) -> bool {
        self.stores.passes(slot)
            && (self.tables || self.admits(world, slot, plan))
            && (self.masked || stores_pass(world, slot, plan, self.covered))
    }

    /// Matching-row mask for up to 32 live slots, assuming covered components are present.
    pub(crate) fn passing(&mut self, world: &World, slots: &[u32], plan: &ResolvedPlan) -> u32 {
        let mut rows = self.stores.passing(slots);
        if !self.masked && rows != 0 {
            let (bits, word) = (world.allocator.stores(), self.stores.word());
            rows = pass_others(rows, bits, slots, &plan.terms, word, self.covered);
        }
        if !self.tables {
            for (row, &slot) in slots.iter().enumerate() {
                if rows >> row & 1 != 0 && !self.admits(world, slot, plan) {
                    rows &= !(1 << row);
                }
            }
        }
        rows
    }

    /// Whether the archetype of the live entity in `slot` satisfies the table terms.
    #[inline(always)]
    pub(crate) fn admits(&mut self, world: &World, slot: u32, plan: &ResolvedPlan) -> bool {
        let location = world.table_location(slot);
        let archetype = location.map_or(NO_TABLE, |(archetype, _)| archetype);
        if self.last != archetype {
            self.last = archetype;
            self.admitted = archetype_passes(world, archetype, plan, self.covered);
        }
        self.admitted
    }
}

#[inline(never)]
fn settles_all(plan: &ResolvedPlan, covered: [u32; 2], tables: bool) -> bool {
    let mut terms = plan.terms.iter();
    terms.all(|term| settles(term, covered, tables))
}

/// Whether the rows vouch for a term: they have the covered components, or come from archetypes
/// that satisfy the table terms.
fn settles(term: &Term, covered: [u32; 2], tables: bool) -> bool {
    tables && term.table || covers(covered, term)
}

fn covers(covered: [u32; 2], term: &Term) -> bool {
    term.wanted && covered.contains(&term.index)
}

#[inline(never)]
fn archetype_passes(world: &World, archetype: u32, plan: &ResolvedPlan, covered: [u32; 2]) -> bool {
    let has =
        |index| archetype != NO_TABLE && world.archetypes.column_of(archetype, index).is_some();
    let mut terms = plan.terms.iter();
    terms.all(|term| !term.table || covers(covered, term) || has(term.index) == term.wanted)
}

/// Tests sparse terms one by one, when their bits lie in more than one word.
#[inline(never)]
fn stores_pass(world: &World, slot: u32, plan: &ResolvedPlan, covered: [u32; 2]) -> bool {
    let has = |index| world.allocator.stores().contains(slot, index as usize);
    let mut terms = plan.terms.iter();
    terms.all(|term| term.table || covers(covered, term) || has(term.index) == term.wanted)
}

#[inline(always)]
pub(crate) fn entity_matches_structural(
    world: &World,
    entity: EntityId,
    plan: &ResolvedPlan,
    settled: &mut Settled<'_>,
) -> bool {
    world.is_alive(entity) && settled.passes(world, entity.slot(), plan)
}

/// Tests unsettled structural terms and the optional change window for a known-live entity.
/// Covered required components must be guaranteed by the source or fetched before yielding.
#[inline(always)]
pub(crate) fn row_matches(
    world: &World,
    entity: EntityId,
    plan: &ResolvedPlan,
    settled: &mut Settled<'_>,
    window: Option<Window>,
) -> bool {
    settled.passes(world, entity.slot(), plan)
        && window.map_or(true, |(since, captured_now)| {
            entity_matches_temporal(world, entity, plan, since, captured_now)
        })
}

pub(crate) fn entity_matches(
    world: &World,
    entity: EntityId,
    plan: &ResolvedPlan,
    settled: &mut Settled<'_>,
    since: ChangeTick,
    captured_now: ChangeTick,
) -> bool {
    entity_matches_structural(world, entity, plan, settled)
        && entity_matches_temporal(world, entity, plan, since, captured_now)
}

/// Matches any selected tick in `(since, captured_now]`. Plans may request added
/// or changed ticks, never both. These ticks are independent of lifecycle channels.
#[inline(never)]
pub(crate) fn entity_matches_temporal(
    world: &World,
    entity: EntityId,
    plan: &ResolvedPlan,
    since: ChangeTick,
    captured_now: ChangeTick,
) -> bool {
    if !plan.added_indices.is_empty()
        && !plan.added_indices.iter().any(|&index| {
            tick_in_window(
                world.component_added_tick(entity, index),
                since,
                captured_now,
            )
        })
    {
        return false;
    }
    if !plan.changed_indices.is_empty()
        && !plan.changed_indices.iter().any(|&index| {
            tick_in_window(
                world.component_changed_tick(entity, index),
                since,
                captured_now,
            )
        })
    {
        return false;
    }
    true
}

pub(crate) fn validate_exact_ids(world: &World, plan: &ResolvedPlan) -> Result<(), QueryError> {
    let TraversalSource::Exact { ids } = &plan.traversal else {
        return Ok(());
    };
    if ids
        .ordered()
        .iter()
        .any(|&entity| !world.owns_entity(entity))
    {
        return Err(QueryError::WrongOwner);
    }
    validate_exact_availability(world, plan)
}

/// Rechecks availability and live duplicates without repeating list ownership validation.
/// Prepared handles validate ownership when binding the immutable list.
pub(crate) fn validate_exact_availability(
    world: &World,
    plan: &ResolvedPlan,
) -> Result<(), QueryError> {
    let TraversalSource::Exact { ids } = &plan.traversal else {
        return Ok(());
    };
    if plan.exact_id_policy == Some(ExactIdPolicy::ErrorOnUnavailable) {
        let mut settled = Settled::unvouched(world, plan);
        for &entity in ids.ordered().iter() {
            if !entity_matches_structural(world, entity, plan, &mut settled) {
                return Err(QueryError::MissingExactId { entity });
            }
        }
    }
    if let Some(entity) = ids.repeated_ids().find(|&entity| world.is_alive(entity)) {
        return Err(QueryError::DuplicateExactId { entity });
    }
    Ok(())
}

fn tick_in_window(tick: Option<ChangeTick>, since: ChangeTick, captured_now: ChangeTick) -> bool {
    tick.is_some_and(|tick| inside(tick.raw(), &(since, captured_now)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::query::ExactIdPolicy;
    use crate::time::ChangeTick;
    use crate::world::WorldBuilder;

    #[derive(Clone, Copy)]
    struct Marker(u8);

    #[derive(Clone, Copy)]
    struct Other;

    #[derive(Clone, Copy)]
    struct RequiredTag;

    #[derive(Clone, Copy)]
    struct BlockedTag;

    fn sparse_plan(primary: usize) -> ResolvedPlan {
        ResolvedPlan {
            fingerprint: 1,
            primary_index: primary,
            primary_is_table: false,
            traversal: TraversalSource::Sparse {
                component_index: primary,
            },
            terms: alloc::vec![Term {
                index: primary as u32,
                table: false,
                wanted: true
            }],
            added_indices: alloc::vec![],
            changed_indices: alloc::vec![],
            exact_id_policy: None,
        }
    }

    #[test]
    fn entity_matches_structural_rejects_reserved_entities() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("marker");
        let mut world = builder.build().expect("build");
        let reserved = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        let plan = sparse_plan(0);
        assert!(!entity_matches_structural(
            &world,
            reserved,
            &plan,
            &mut Settled::unvouched(&world, &plan)
        ));
    }

    #[test]
    fn entity_matches_structural_rejects_stale_generations() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("marker");
        let mut world = builder.build().expect("build");
        let live = world.spawn().expect("live");
        let stale = live.with_generation(live.generation().wrapping_add(1));
        let plan = sparse_plan(0);
        assert!(!world.is_alive(stale));
        assert!(!entity_matches_structural(
            &world,
            stale,
            &plan,
            &mut Settled::unvouched(&world, &plan)
        ));
    }

    #[test]
    fn entity_matches_structural_rejects_dead_and_reserved_entities() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("marker");
        let mut world = builder.build().expect("build");
        let live = world.spawn().expect("live");
        world.insert(live, Marker(1)).expect("insert");
        let plan = sparse_plan(0);

        world.despawn(live).expect("despawn");
        assert!(!entity_matches_structural(
            &world,
            live,
            &plan,
            &mut Settled::unvouched(&world, &plan)
        ));

        let reserved = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        assert!(!entity_matches_structural(
            &world,
            reserved,
            &plan,
            &mut Settled::unvouched(&world, &plan)
        ));
    }

    #[test]
    fn entity_matches_rejects_changed_outside_window_and_missing_ticks() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("marker");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Marker(1)).expect("insert");
        world
            .get_mut::<Marker>(entity)
            .expect("mut")
            .expect("present")
            .0 = 2;

        let mut plan = sparse_plan(0);
        plan.changed_indices = alloc::vec![0];
        let since = ChangeTick::from_raw(10);
        let captured_now = ChangeTick::from_raw(20);
        assert!(!entity_matches(
            &world,
            entity,
            &plan,
            &mut Settled::unvouched(&world, &plan),
            since,
            captured_now
        ));

        plan.added_indices = alloc::vec![0];
        plan.changed_indices.clear();
        assert!(!entity_matches(
            &world,
            entity,
            &plan,
            &mut Settled::unvouched(&world, &plan),
            ChangeTick::from_raw(100),
            ChangeTick::from_raw(200),
        ));
    }

    #[test]
    fn validate_exact_ids_ignores_non_exact_traversal_with_error_policy() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("marker");
        let world = builder.build().expect("build");
        let mut plan = sparse_plan(0);
        plan.exact_id_policy = Some(ExactIdPolicy::ErrorOnUnavailable);
        assert!(validate_exact_ids(&world, &plan).is_ok());
    }

    #[test]
    fn next_newer_continues_past_groups_of_ticks_after_the_window() {
        let window = (ChangeTick::from_raw(5), ChangeTick::from_raw(7));
        let mut ticks = [9; 30];
        for row in [8, 15, 29] {
            ticks[row] = 6 + row as u64 % 2;
        }
        let mut found = next_newer(&ticks, 0, &window);
        assert_eq!(
            [found.pop(), found.pop(), found.pop()],
            [Some(8), Some(15), None]
        );
        let mut found = next_newer(&ticks, found.end, &window);
        assert_eq!([found.pop(), found.pop()], [Some(29), None]);
        assert_eq!(next_newer(&ticks, found.end, &window).rows, 0);
    }

    #[test]
    fn tick_in_window_rejects_missing_ticks() {
        assert!(!tick_in_window(
            None,
            ChangeTick::ZERO,
            ChangeTick::from_raw(1)
        ));
    }

    #[test]
    fn covered_structural_matching_still_enforces_uncovered_filters_and_tags() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("marker");
        builder
            .register_component::<Other>(ComponentOptions::sparse())
            .expect("other");
        let required_tag = builder
            .register_component::<RequiredTag>(ComponentOptions::tag())
            .expect("required tag");
        let blocked_tag = builder
            .register_component::<BlockedTag>(ComponentOptions::tag())
            .expect("blocked tag");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Marker(1)).expect("marker");
        world.add_tag(entity, &required_tag).expect("required tag");

        let marker = world.component_index::<Marker>().expect("marker index");
        let other = world.component_index::<Other>().expect("other index");
        let term = |index: usize, wanted| Term {
            index: index as u32,
            table: false,
            wanted,
        };
        // Nothing masked, as for stores whose bits lie in another word.
        let covering = |covered: [usize; 2]| Settled {
            covered: covered.map(|index| index as u32),
            ..Settled::NOTHING
        };
        let both = [marker, other];
        let marker_only = [marker; 2];
        let mut plan = sparse_plan(marker);
        assert!(Settled::open(&world, &plan, [marker; 2], false, true).is_none());
        plan.terms.push(term(other, true));
        assert!(Settled::open(&world, &plan, [marker; 2], false, true).is_some());
        assert!(Settled::open(&world, &plan, [marker, other], false, true).is_none());
        plan.terms.push(term(required_tag.index(), true));
        plan.terms.push(term(blocked_tag.index(), false));

        assert!(row_matches(
            &world,
            entity,
            &plan,
            &mut covering(both),
            None
        ));
        assert!(!row_matches(
            &world,
            entity,
            &plan,
            &mut covering(marker_only),
            None
        ));
        world
            .remove_tag(entity, &required_tag)
            .expect("remove required");
        assert!(!row_matches(
            &world,
            entity,
            &plan,
            &mut covering(both),
            None
        ));
        world
            .add_tag(entity, &required_tag)
            .expect("restore required");
        world.add_tag(entity, &blocked_tag).expect("blocked tag");
        let window = Some((ChangeTick::ZERO, world.change_tick()));
        assert!(!row_matches(
            &world,
            entity,
            &plan,
            &mut covering(both),
            window
        ));
        world.remove_tag(entity, &blocked_tag).expect("unblock");
        plan.terms.push(term(other, false));
        world.insert(entity, Other).expect("other");
        assert!(!row_matches(
            &world,
            entity,
            &plan,
            &mut covering(both),
            None
        ));

        let plan = sparse_plan(marker);
        assert!(entity_matches_structural(
            &world,
            entity,
            &plan,
            &mut Settled::unvouched(&world, &plan)
        ));
        let stale = entity.with_generation(entity.generation().wrapping_add(1));
        assert!(!entity_matches_structural(
            &world,
            stale,
            &plan,
            &mut Settled::unvouched(&world, &plan)
        ));
        let reserved = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        assert_eq!(world.allocator.row_entity(entity.slot()), entity);
        assert!(!entity_matches_structural(
            &world,
            reserved,
            &plan,
            &mut Settled::unvouched(&world, &plan)
        ));
    }

    #[test]
    fn duplicate_validation_skips_repeated_unavailable_ids() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("marker");
        let mut world = builder.build().expect("build");
        let stale = world.spawn().expect("spawn");
        world.despawn(stale).expect("despawn");

        let reserved = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        let mut plan = sparse_plan(0);
        plan.traversal = TraversalSource::exact(&[stale, reserved, stale, reserved]);
        plan.exact_id_policy = Some(ExactIdPolicy::SkipUnavailable);
        assert!(validate_exact_ids(&world, &plan).is_ok());
    }
}
