//! Reusable prepared queries with optional membership or result materialization.
//!
//! Owner-scoped handles refresh materialized entity ids before each execution and apply the
//! chosen [`QueryWindow`] without caching component values. Exact-id queries support only
//! [`QueryPolicy::Prepared`], preserving caller order; other row order depends on the driver or
//! materialized membership, and delta removals may reorder it.

use alloc::rc::Rc;
use alloc::vec::Vec;
use core::marker::PhantomData;
use core::num::NonZeroU32;

use crate::entity::EntityId;
use crate::query::{
    KnownRows, Query1, Query2, QueryCursor, QueryEffects, QueryError, QuerySpec, Reading,
};
use crate::time::ChangeTick;
use crate::world::query::cache::QueryTopologySnapshot;
use crate::world::query::collect::{
    collect_query1_structural_members, collect_query1_structural_members_into,
};
use crate::world::query::filter::{
    entity_matches_structural, validate_exact_availability, validate_exact_ids, Settled,
};
use crate::world::query::plan::{ResolvedPlan, TraversalSource};
use crate::world::query::spec::{ComponentType, SecondComponent};
use crate::world::{World, WorldOwner};

/// How a prepared query reuses its plan or materializes matching entity ids between executions.
///
/// `Membership` and `Result` refresh their ID lists in place. A smaller result
/// retains the buffer's capacity for later growth until the query is dropped.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum QueryPolicy {
    /// Reuse only the resolved plan and traverse sparse or table storage each execution.
    #[default]
    Prepared,
    /// Keep structural membership and apply added/changed windows during traversal.
    Membership,
    /// Maintain structural membership from the world's query delta log; apply windows per execution.
    /// Removals use swap removal, so membership order is not stable.
    DeltaMembership,
    /// Keep matching entity ids, rebuilding when structural dependencies change.
    /// Specs with added/changed filters are rejected; component values are never cached.
    Result,
}

/// Added/changed window for one prepared-query execution.
///
/// Only added/changed filters use this window. Read cursors advance to the captured upper tick
/// on exhaustion; mutation cursors advance to the pre-traversal tick only after success, leaving
/// changes made by callbacks observable in the next window. Errors do not roll back mutations.
pub enum QueryWindow<'a> {
    /// Traverse from the start of change history.
    All,
    /// Half-open window `(tick, captured_now]`.
    Since(ChangeTick),
    /// Reusable cursor bound to this prepared query's fingerprint.
    Cursor(&'a mut QueryCursor),
}

impl<'a> QueryWindow<'a> {
    /// Window from the start of change history.
    pub const fn all() -> Self {
        Self::All
    }

    /// Explicit half-open added/changed window.
    pub const fn since(tick: ChangeTick) -> Self {
        Self::Since(tick)
    }

    /// Cursor-backed added/changed window for repeated traversals.
    pub fn cursor(cursor: &mut QueryCursor) -> QueryWindow<'_> {
        QueryWindow::Cursor(cursor)
    }

    pub(crate) fn into_parts(
        self,
        world: &World,
        fingerprint: u64,
    ) -> Result<(ChangeTick, Option<&'a mut QueryCursor>), QueryError> {
        match self {
            Self::All => Ok((ChangeTick::ZERO, None)),
            Self::Since(tick) => Ok((tick, None)),
            Self::Cursor(cursor) => {
                cursor.validate(world, fingerprint)?;
                Ok((cursor.since(), Some(cursor)))
            }
        }
    }
}

/// Owner-scoped, reusable single-component query with optional materialized membership.
pub struct PreparedQuery1<T: 'static> {
    binding: Binding,
    marker: PhantomData<fn() -> T>,
}

/// Owner-scoped, reusable two-component query with driver reselection and optional materialization.
pub struct PreparedQuery2<A: 'static, B: 'static> {
    binding: Binding,
    second: Second,
    marker: PhantomData<fn() -> (A, B)>,
}

/// The parts of a prepared query that do not depend on its component types.
struct Binding {
    owner: WorldOwner,
    plan: Rc<ResolvedPlan>,
    /// Last validated topology revision; 0 forces validation on the first execution.
    caught_up_with: u64,
    materialization: Materialization,
    /// As of the last catch-up.
    known: KnownRows,
    mutation_scratch: Vec<EntityId>,
}

/// The second component of a pair, and the revisions of both when their driver was chosen and
/// when the rows of their stores were compared.
struct Second {
    index: usize,
    is_table: bool,
    driver_revisions: (u64, u64),
    aligned_revisions: (u64, u64),
}

struct Run<'c> {
    since: ChangeTick,
    captured_now: ChangeTick,
    cursor: Option<&'c mut QueryCursor>,
}

enum Materialization {
    Prepared,
    Listed(MaterializedSet),
    DeltaMembership(DeltaSet),
}

struct MaterializedSet {
    topology: QueryTopologySnapshot,
    ids: Vec<EntityId>,
}

impl MaterializedSet {
    /// Collects the matching ids, or returns whether every row of the plan's sparse driver matches.
    /// The list would then repeat the store's rows, which keep their order until the driver's
    /// component revision changes.
    fn collect(&mut self, world: &World, plan: &ResolvedPlan) -> bool {
        let mut terms = plan.terms.iter();
        match plan.traversal {
            TraversalSource::Sparse { component_index }
                if terms.all(|term| term.wanted && term.index as usize == component_index) =>
            {
                true
            }
            _ => {
                collect_query1_structural_members_into(world, plan, &mut self.ids);
                matches!(plan.traversal, TraversalSource::Sparse { component_index }
                    if world.query_component_population(component_index, false) == self.ids.len())
            }
        }
    }
}

// Both dense lists hold at most one row per allocator slot. The allocator's
// checked next-slot increment means slot u32::MAX is never issued.
pub(crate) fn encode_delta_row(index: usize) -> NonZeroU32 {
    assert!(index < u32::MAX as usize, "delta row out of range");
    NonZeroU32::new(index as u32 + 1).expect("one-based delta row")
}

pub(crate) fn decode_delta_row(row: NonZeroU32) -> usize {
    (row.get() - 1) as usize
}

struct DeltaSet {
    topology_revision: u64,
    ids: Vec<EntityId>,
    reverse: Vec<Option<NonZeroU32>>,
    changed: Vec<EntityId>,
    changed_reverse: Vec<Option<NonZeroU32>>,
    cursor: Rc<core::cell::Cell<u64>>,
}

impl Materialization {
    fn build(
        world: &mut World,
        plan: &ResolvedPlan,
        policy: QueryPolicy,
    ) -> Result<Self, QueryError> {
        if !matches!(policy, QueryPolicy::Prepared)
            && matches!(plan.traversal, TraversalSource::Exact { .. })
        {
            return Err(QueryError::UnsupportedCachePolicy {
                detail: alloc::string::String::from(
                    "materialized policies do not support exact-id query order",
                ),
            });
        }
        if matches!(policy, QueryPolicy::Result) && plan.windowed() {
            return Err(QueryError::MovingChangeWindow);
        }

        Ok(match policy {
            QueryPolicy::Prepared => Self::Prepared,
            // A result has no change window, so it holds the same rows as a membership.
            QueryPolicy::Membership | QueryPolicy::Result => Self::Listed(MaterializedSet {
                topology: QueryTopologySnapshot::capture(world, plan),
                ids: Vec::new(),
            }),
            QueryPolicy::DeltaMembership => {
                let ids = collect_query1_structural_members(world, plan);
                let reverse = build_reverse(&ids);
                Self::DeltaMembership(DeltaSet {
                    topology_revision: world.query_topology_revision(),
                    ids,
                    reverse,
                    changed: Vec::new(),
                    changed_reverse: Vec::new(),
                    cursor: world.register_query_delta_cursor(),
                })
            }
        })
    }

    /// Whether a structural change since the last execution can affect the rows or their driver.
    fn is_stale(&mut self, world: &World) -> bool {
        match self {
            Self::Listed(set) => topology_changed(&mut set.topology, world),
            _ => true,
        }
    }

    /// Returns whether every row of the plan's sparse driver matches, which leaves no ids to list.
    fn refresh(&mut self, world: &World, plan: &ResolvedPlan) -> bool {
        match self {
            Self::Prepared => {}
            Self::Listed(set) => {
                set.topology.refresh_typed_revisions(world);
                return set.collect(world, plan);
            }
            Self::DeltaMembership(set) => {
                let revision = world.query_topology_revision();
                if set.topology_revision != revision {
                    let mut settled = Settled::unvouched(world, plan);
                    if let Some(entity) = world.collect_query_delta_entities(
                        &set.cursor,
                        plan,
                        &mut set.changed,
                        &mut set.changed_reverse,
                    ) {
                        update_delta_entity(set, world, plan, &mut settled, entity);
                    } else {
                        for index in 0..set.changed.len() {
                            let entity = set.changed[index];
                            update_delta_entity(set, world, plan, &mut settled, entity);
                        }
                    }
                    set.topology_revision = revision;
                }
            }
        }
        false
    }

    /// The listed ids, unless the rows of the sparse driver stand for them.
    fn ids(&self, known: KnownRows) -> Option<&[EntityId]> {
        match self {
            Self::Prepared => None,
            Self::Listed(set) => (!known.all_match).then_some(&set.ids),
            Self::DeltaMembership(set) => Some(&set.ids),
        }
    }
}

fn topology_changed(topology: &mut QueryTopologySnapshot, world: &World) -> bool {
    let revision = world.query_topology_revision();
    if topology.observed_global_revision() == revision {
        return false;
    }
    if topology.dependencies_are_current(world) {
        topology.observe_global_revision(revision);
        false
    } else {
        true
    }
}

fn build_reverse(ids: &[EntityId]) -> Vec<Option<NonZeroU32>> {
    let Some(max_slot) = ids.iter().map(|entity| entity.slot() as usize).max() else {
        return Vec::new();
    };
    let mut reverse = alloc::vec![None; max_slot + 1];
    for (index, entity) in ids.iter().enumerate() {
        reverse[entity.slot() as usize] = Some(encode_delta_row(index));
    }
    reverse
}

fn update_delta_entity(
    set: &mut DeltaSet,
    world: &World,
    plan: &ResolvedPlan,
    settled: &mut Settled<'_>,
    entity: EntityId,
) {
    let slot = entity.slot() as usize;
    let existing = set
        .reverse
        .get(slot)
        .copied()
        .flatten()
        .map(decode_delta_row);
    let matches = entity_matches_structural(world, entity, plan, settled);

    if let Some(index) = existing {
        if set.ids.get(index) == Some(&entity) && matches {
            return;
        }
        remove_delta_index(set, index);
    }
    if matches {
        if set.reverse.len() <= slot {
            set.reverse.resize(slot + 1, None);
        }
        let row = encode_delta_row(set.ids.len());
        set.ids.push(entity);
        set.reverse[slot] = Some(row);
    }
}

fn remove_delta_index(set: &mut DeltaSet, index: usize) {
    let removed = set.ids.swap_remove(index);
    set.reverse[removed.slot() as usize] = None;
    if let Some(&moved) = set.ids.get(index) {
        set.reverse[moved.slot() as usize] = Some(encode_delta_row(index));
    }
}

impl World {
    /// Bind a reusable query for `T` to this world.
    ///
    /// Exact IDs require [`QueryPolicy::Prepared`] and preserve caller order.
    /// [`QueryPolicy::Result`] rejects `added` and `changed` filters because their
    /// matches depend on the [`QueryWindow`] supplied at execution.
    pub fn prepare_query1<T: 'static>(
        &mut self,
        spec: QuerySpec,
        policy: QueryPolicy,
    ) -> Result<PreparedQuery1<T>, QueryError> {
        let (binding, _) = Binding::new(self, spec, policy, ComponentType::of::<T>(), None)?;
        Ok(PreparedQuery1 {
            binding,
            marker: PhantomData,
        })
    }

    /// Bind a reusable query for entities with both `A` and `B` to this world.
    ///
    /// The same policy restrictions apply as for [`Self::prepare_query1`]. Without
    /// exact IDs, traversal order can change as component populations change.
    pub fn prepare_query2<A: 'static, B: 'static>(
        &mut self,
        spec: QuerySpec,
        policy: QueryPolicy,
    ) -> Result<PreparedQuery2<A, B>, QueryError> {
        let second = Some(ComponentType::of::<B>());
        let (binding, second) = Binding::new(self, spec, policy, ComponentType::of::<A>(), second)?;
        let (index, is_table) = second.expect("a second component was resolved");
        Ok(PreparedQuery2 {
            binding,
            second: Second {
                index,
                is_table,
                // The smaller component set may have changed since the plan was cached.
                driver_revisions: (u64::MAX, u64::MAX),
                aligned_revisions: (u64::MAX, u64::MAX),
            },
            marker: PhantomData,
        })
    }
}

impl Binding {
    #[inline(never)]
    fn new(
        world: &mut World,
        spec: QuerySpec,
        policy: QueryPolicy,
        first: ComponentType,
        second: Option<ComponentType>,
    ) -> Result<(Self, SecondComponent), QueryError> {
        let (plan, second) = world.resolve_plan(&spec, first, second)?;
        validate_exact_ids(world, &plan)?;
        let mut materialization = Materialization::build(world, &plan, policy)?;
        let known = KnownRows {
            all_match: materialization.refresh(world, &plan),
            aligned: false,
        };
        let binding = Self {
            owner: world.owner_token(),
            materialization,
            known,
            plan,
            caught_up_with: 0,
            mutation_scratch: Vec::new(),
        };
        Ok((binding, second))
    }

    /// Validates ownership, refreshes structural state, and captures the execution window.
    fn start<'c>(
        &mut self,
        world: &World,
        window: QueryWindow<'c>,
        second: Option<&mut Second>,
    ) -> Result<Run<'c>, QueryError> {
        if !self.owner.same(world.owner()) {
            return Err(QueryError::WrongOwner);
        }
        // Drivers, listed ids and materialized ids can only go stale with this revision.
        if self.caught_up_with != world.query_topology_revision() {
            self.catch_up(world, second)?;
        }
        let captured_now = world.change_tick();
        let (since, cursor) = window.into_parts(world, self.plan.fingerprint)?;
        Ok(Run {
            since,
            captured_now,
            cursor,
        })
    }

    #[inline(never)]
    fn catch_up(&mut self, world: &World, second: Option<&mut Second>) -> Result<(), QueryError> {
        let stale = self.materialization.is_stale(world);
        if let Some(second) = second {
            self.compare_stores(world, second, stale);
        }
        validate_exact_availability(world, &self.plan)?;
        if stale {
            self.known.all_match = self.materialization.refresh(world, &self.plan);
        }
        self.caught_up_with = world.query_topology_revision();
        Ok(())
    }

    #[inline(always)]
    fn read<'w, 'c>(
        &'w mut self,
        world: &'w mut World,
        window: QueryWindow<'c>,
        second: Option<&mut Second>,
    ) -> Result<Reading<'w, 'c>, QueryError> {
        let run = self.start(world, window, second)?;
        let listed = self.read_from(world);
        let window = (run.since, run.captured_now);
        Ok(Reading::new(
            world, &self.plan, window, run.cursor, listed, self.known,
        ))
    }

    /// Returns structurally validated ids, or refreshes the table driver's archetype list.
    #[inline(never)]
    fn read_from(&self, world: &mut World) -> Option<&[EntityId]> {
        if let TraversalSource::Exact { ids } = &self.plan.traversal {
            // Strict preflight checked every structural predicate, in caller order.
            // The iterator borrows the world until it releases this slice.
            let strict = Some(crate::query::ExactIdPolicy::ErrorOnUnavailable);
            return (self.plan.exact_id_policy == strict).then(|| ids.ordered().as_ref());
        }
        let ids = self.materialization.ids(self.known);
        if let (None, TraversalSource::Table { component_index }) = (ids, &self.plan.traversal) {
            world.ensure_table_archetypes(*component_index);
        }
        ids
    }

    /// Finds out which component of a pair has fewer entities, and whether their rows align.
    /// Rows that are not `stale` also keep the driver whose order they have.
    fn compare_stores(&mut self, world: &World, second: &mut Second, stale: bool) {
        if matches!(self.plan.traversal, TraversalSource::Exact { .. }) {
            return;
        }

        let revisions = (
            world.query_component_topology_revision(self.plan.primary_index),
            world.query_component_topology_revision(second.index),
        );
        if second.aligned_revisions != revisions {
            let slots = |index| world.sparse_dense_slots(index).unwrap_or_default();
            let (a, b) = (slots(self.plan.primary_index), slots(second.index));
            let rows = a.len().min(b.len());
            // Entities spawned with both components keep their stores in the same order.
            self.known.aligned =
                !self.plan.primary_is_table && !second.is_table && a[..rows] == b[..rows];
            second.aligned_revisions = revisions;
        }
        if !stale || second.driver_revisions == revisions {
            return;
        }

        let primary_len =
            world.query_component_population(self.plan.primary_index, self.plan.primary_is_table);
        let second_len = world.query_component_population(second.index, second.is_table);
        let (component_index, is_table) = if second_len < primary_len {
            (second.index, second.is_table)
        } else {
            (self.plan.primary_index, self.plan.primary_is_table)
        };
        let traversal = if is_table {
            TraversalSource::Table { component_index }
        } else {
            TraversalSource::Sparse { component_index }
        };

        if !same_traversal(&self.plan.traversal, &traversal) {
            Rc::make_mut(&mut self.plan).traversal = traversal;
        }
        second.driver_revisions = revisions;
    }
}

impl<T: 'static> PreparedQuery1<T> {
    /// Read iterator over matches for the chosen [`QueryWindow`].
    #[inline(always)]
    pub fn iter<'w, 'c>(
        &'w mut self,
        world: &'w mut World,
        window: QueryWindow<'c>,
    ) -> Result<Query1<'w, 'c, T>, QueryError> {
        Query1::new(self.binding.read(world, window, None)?)
    }

    /// Mutable traversal with callback-scoped borrows over the chosen window.
    pub fn for_each_mut(
        &mut self,
        world: &mut World,
        window: QueryWindow<'_>,
        f: impl FnMut(EntityId, &mut T) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.for_each_mut_inner(world, window, f)
    }

    /// Mutable traversal that may enqueue commands or emit declared events.
    pub fn for_each_mut_with_effects(
        &mut self,
        world: &mut World,
        window: QueryWindow<'_>,
        f: impl FnMut(EntityId, &mut T, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.for_each_mut_effects_inner(world, window, f)
    }

    fn for_each_mut_inner(
        &mut self,
        world: &mut World,
        window: QueryWindow<'_>,
        mut f: impl FnMut(EntityId, &mut T) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.for_each_mut_effects_inner(world, window, |entity, value, _| f(entity, value))
    }

    fn for_each_mut_effects_inner(
        &mut self,
        world: &mut World,
        window: QueryWindow<'_>,
        f: impl FnMut(EntityId, &mut T, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let binding = &mut self.binding;
        let run = binding.start(world, window, None)?;
        world.for_each_mut_resolved(
            &binding.plan,
            binding.materialization.ids(binding.known),
            binding.known,
            &mut binding.mutation_scratch,
            run.since,
            run.captured_now,
            f,
        )?;
        if let Some(cursor) = run.cursor {
            cursor.commit(run.captured_now);
        }
        Ok(())
    }
}

impl<A: 'static, B: 'static> PreparedQuery2<A, B> {
    /// Read iterator over matches for the chosen [`QueryWindow`].
    #[inline(always)]
    pub fn iter<'w, 'c>(
        &'w mut self,
        world: &'w mut World,
        window: QueryWindow<'c>,
    ) -> Result<Query2<'w, 'c, A, B>, QueryError> {
        let reading = self.binding.read(world, window, Some(&mut self.second))?;
        Ok(Query2::new(
            reading,
            self.second.index,
            self.second.is_table,
        ))
    }

    /// Mutable traversal borrowing both components for each match.
    pub fn for_each_mut_mut(
        &mut self,
        world: &mut World,
        window: QueryWindow<'_>,
        mut f: impl FnMut(EntityId, &mut A, &mut B) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.for_each_mut_mut_with_effects(world, window, |entity, a, b, _| f(entity, a, b))
    }

    /// Mutable traversal over both components that may enqueue commands or emit declared events.
    pub fn for_each_mut_mut_with_effects(
        &mut self,
        world: &mut World,
        window: QueryWindow<'_>,
        f: impl FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.execute_mut(world, window, f)
    }

    /// Mutable traversal over the first component while borrowing the second immutably.
    pub fn for_each_mut_read(
        &mut self,
        world: &mut World,
        window: QueryWindow<'_>,
        mut f: impl FnMut(EntityId, &mut A, &B) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.for_each_mut_read_with_effects(world, window, |entity, a, b, _| f(entity, a, b))
    }

    /// Mutate A and read B while queuing commands or sending declared events.
    pub fn for_each_mut_read_with_effects(
        &mut self,
        world: &mut World,
        window: QueryWindow<'_>,
        f: impl FnMut(EntityId, &mut A, &B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.execute_mut_read(world, window, f)
    }

    fn execute_mut(
        &mut self,
        world: &mut World,
        window: QueryWindow<'_>,
        f: impl FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let (binding, second) = (&mut self.binding, &mut self.second);
        let run = binding.start(world, window, Some(second))?;
        world.for_each2_mut_resolved(
            &binding.plan,
            self.second.index,
            self.second.is_table,
            binding.materialization.ids(binding.known),
            binding.known,
            &mut binding.mutation_scratch,
            run.since,
            run.captured_now,
            f,
        )?;
        if let Some(cursor) = run.cursor {
            cursor.commit(run.captured_now);
        }
        Ok(())
    }

    fn execute_mut_read(
        &mut self,
        world: &mut World,
        window: QueryWindow<'_>,
        f: impl FnMut(EntityId, &mut A, &B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let (binding, second) = (&mut self.binding, &mut self.second);
        let run = binding.start(world, window, Some(second))?;
        world.for_each2_mut_read_resolved(
            &binding.plan,
            self.second.index,
            self.second.is_table,
            binding.materialization.ids(binding.known),
            binding.known,
            &mut binding.mutation_scratch,
            run.since,
            run.captured_now,
            f,
        )?;
        if let Some(cursor) = run.cursor {
            cursor.commit(run.captured_now);
        }
        Ok(())
    }
}

fn same_traversal(left: &TraversalSource, right: &TraversalSource) -> bool {
    match (left, right) {
        (TraversalSource::All, TraversalSource::All) => true,
        (
            TraversalSource::Sparse {
                component_index: left,
            },
            TraversalSource::Sparse {
                component_index: right,
            },
        )
        | (
            TraversalSource::Table {
                component_index: left,
            },
            TraversalSource::Table {
                component_index: right,
            },
        ) => left == right,
        (TraversalSource::Exact { ids: left }, TraversalSource::Exact { ids: right }) => {
            left.ordered() == right.ordered()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::world::WorldBuilder;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct A(i32);

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct B(i32);

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct C(i32);

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct D(i32);

    fn world() -> World {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<A>(ComponentOptions::sparse())
            .expect("A");
        builder
            .register_component::<B>(ComponentOptions::table())
            .expect("B");
        builder
            .register_component::<C>(ComponentOptions::sparse())
            .expect("C");
        builder
            .register_component::<D>(ComponentOptions::table())
            .expect("D");
        builder.build().expect("world")
    }

    fn delta_state(world: &mut World, plan: &ResolvedPlan) -> DeltaSet {
        let ids = collect_query1_structural_members(world, plan);
        let reverse = build_reverse(&ids);
        let topology_revision = world.query_topology_revision();
        let cursor = world.register_query_delta_cursor();
        DeltaSet {
            topology_revision,
            ids,
            reverse,
            changed: Vec::new(),
            changed_reverse: Vec::new(),
            cursor,
        }
    }

    #[test]
    fn reverse_indexed_delta_handles_add_remove_and_slot_reuse() {
        let mut world = world();
        let first = world.spawn().expect("first");
        world.insert(first, A(1)).expect("A");
        let plan = world
            .resolve_query1_plan::<A>(&QuerySpec::new())
            .expect("plan");
        let mut state = delta_state(&mut world, &plan);

        let second = world.spawn().expect("second");
        world.insert(second, A(2)).expect("A2");
        let third = world.spawn().expect("third");
        world.insert(third, A(3)).expect("A3");
        let single = world.collect_query_delta_entities(
            &state.cursor,
            &plan,
            &mut state.changed,
            &mut state.changed_reverse,
        );
        assert_eq!(single, None);
        let changed = state.changed.clone();
        assert_eq!(changed, alloc::vec![second, third]);
        for entity in changed {
            update_delta_entity(
                &mut state,
                &world,
                &plan,
                &mut Settled::unvouched(&world, &plan),
                entity,
            );
        }
        assert_eq!(state.ids, alloc::vec![first, second, third]);
        assert_eq!(
            state.reverse[second.slot() as usize].map(decode_delta_row),
            Some(1)
        );

        world.remove::<A>(first).expect("remove");
        let single = world.collect_query_delta_entities(
            &state.cursor,
            &plan,
            &mut state.changed,
            &mut state.changed_reverse,
        );
        assert_eq!(single, Some(first));
        assert!(state.changed.is_empty());
        update_delta_entity(
            &mut state,
            &world,
            &plan,
            &mut Settled::unvouched(&world, &plan),
            single.unwrap(),
        );
        assert_eq!(state.ids.len(), 2);
        assert!(state.ids.contains(&second));
        assert!(state.ids.contains(&third));
        assert_eq!(state.reverse[first.slot() as usize], None);
        assert_eq!(
            state.reverse[second.slot() as usize].map(decode_delta_row),
            state.ids.iter().position(|&entity| entity == second)
        );

        world.despawn(second).expect("despawn");
        // A different slot changes between generations of `second`.
        world.remove::<A>(third).expect("remove third");
        world.insert(third, A(3)).expect("restore third");
        let replacement = world.spawn().expect("replacement");
        assert_eq!(replacement.slot(), second.slot());
        world.insert(replacement, A(4)).expect("replacement A");
        let single = world.collect_query_delta_entities(
            &state.cursor,
            &plan,
            &mut state.changed,
            &mut state.changed_reverse,
        );
        assert_eq!(single, None);
        let changed = state.changed.clone();
        // Changes are deduplicated by slot and retain the newest generation.
        assert_eq!(changed, alloc::vec![replacement, third]);
        for entity in changed {
            update_delta_entity(
                &mut state,
                &world,
                &plan,
                &mut Settled::unvouched(&world, &plan),
                entity,
            );
        }
        assert_eq!(state.ids, alloc::vec![third, replacement]);
        assert_eq!(
            state.reverse[third.slot() as usize].map(decode_delta_row),
            state.ids.iter().position(|&entity| entity == third)
        );
        assert_eq!(
            state.reverse[replacement.slot() as usize].map(decode_delta_row),
            state.ids.iter().position(|&entity| entity == replacement)
        );
    }

    #[test]
    fn materialized_policies_track_structural_changes() {
        for policy in [
            QueryPolicy::Membership,
            QueryPolicy::DeltaMembership,
            QueryPolicy::Result,
        ] {
            let mut world = world();
            let mut query = world
                .prepare_query1::<A>(QuerySpec::new(), policy)
                .expect("prepare");
            let entity = world.spawn().expect("spawn");
            world.insert(entity, A(3)).expect("insert");
            assert_eq!(
                query
                    .iter(&mut world, QueryWindow::All)
                    .expect("iter")
                    .count(),
                1
            );
            world.remove::<A>(entity).expect("remove");
            assert_eq!(
                query
                    .iter(&mut world, QueryWindow::All)
                    .expect("iter")
                    .count(),
                0
            );
        }
    }

    #[test]
    fn current_delta_query_skips_prefix_retained_for_lagging_query() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        let mut current = world
            .prepare_query1::<A>(QuerySpec::new(), QueryPolicy::DeltaMembership)
            .expect("current");
        let mut lagging = world
            .prepare_query1::<A>(QuerySpec::new(), QueryPolicy::DeltaMembership)
            .expect("lagging");

        for value in 0..32 {
            if value % 2 == 0 {
                world.insert(entity, A(value)).expect("insert");
            } else {
                world.remove::<A>(entity).expect("remove");
            }
            let expected = usize::from(value % 2 == 0);
            assert_eq!(
                current
                    .iter(&mut world, QueryWindow::All)
                    .expect("current refresh")
                    .count(),
                expected
            );
        }

        // The lagging cursor pins the full log, but both materializations still
        // converge on the same final membership when it eventually catches up.
        assert_eq!(world.query_delta_log_len_for_test(), 32);
        assert_eq!(
            lagging
                .iter(&mut world, QueryWindow::All)
                .expect("lagging refresh")
                .count(),
            0
        );
        assert_eq!(
            current
                .iter(&mut world, QueryWindow::All)
                .expect("current remains current")
                .count(),
            0
        );
        // Once nothing lags, the log stays bounded, and it empties after the last query is gone.
        drop(lagging);
        for value in 32..500 {
            world.insert(entity, A(value)).expect("insert");
            world.remove::<A>(entity).expect("remove");
            current
                .iter(&mut world, QueryWindow::All)
                .expect("current refresh");
            assert!(world.query_delta_log_len_for_test() <= 64);
        }
        drop(current);
        for value in 0..33 {
            world
                .insert(entity, A(value))
                .expect("insert without readers");
            world.remove::<A>(entity).expect("remove without readers");
        }
        assert_eq!(world.query_delta_log_len_for_test(), 0);
    }

    #[test]
    fn delta_sequence_exhaustion_rebases_retained_log_and_cursors() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        let plan = world
            .resolve_query1_plan::<A>(&QuerySpec::new())
            .expect("plan");
        let cursor = world.register_query_delta_cursor();
        world.seed_query_delta_exhaustion_for_test(&cursor, entity, plan.primary_index);

        world.insert(entity, A(1)).expect("insert after rebase");
        assert_eq!(cursor.get(), 0);
        assert_eq!(world.query_delta_sequences_for_test(), alloc::vec![0, 1]);

        let mut changed = Vec::new();
        let mut reverse = Vec::new();
        assert_eq!(
            world.collect_query_delta_entities(&cursor, &plan, &mut changed, &mut reverse),
            None
        );
        assert_eq!(changed, alloc::vec![entity]);
        assert_eq!(cursor.get(), 2);
    }

    #[test]
    fn delta_cursor_offsets_clamp_before_and_after_retained_range() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        let plan = world
            .resolve_query1_plan::<A>(&QuerySpec::new())
            .expect("plan");
        let cursor = world.register_query_delta_cursor();
        world.insert(entity, A(1)).expect("insert one");
        world.remove::<A>(entity).expect("remove one");
        world.insert(entity, A(2)).expect("insert two");

        cursor.set(2);
        world.prune_query_delta_changes();
        world.remove::<A>(entity).expect("remove two");
        assert_eq!(world.query_delta_sequences_for_test(), alloc::vec![2, 3]);

        let mut changed = Vec::new();
        let mut reverse = Vec::new();
        cursor.set(0);
        assert_eq!(
            world.collect_query_delta_entities(&cursor, &plan, &mut changed, &mut reverse),
            None
        );
        assert_eq!(changed, alloc::vec![entity]);
        assert_eq!(cursor.get(), 4);

        cursor.set(99);
        assert_eq!(
            world.collect_query_delta_entities(&cursor, &plan, &mut changed, &mut reverse),
            None
        );
        assert!(changed.is_empty());
        assert_eq!(cursor.get(), 4);
    }

    #[test]
    fn mixed_mut_read_updates_only_a() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, A(2)).expect("A");
        world.insert(entity, B(5)).expect("B");
        let mut query = world
            .prepare_query2::<A, B>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("prepare");
        let before_b =
            world.component_changed_tick(entity, world.component_index::<B>().expect("B index"));
        query
            .for_each_mut_read(&mut world, QueryWindow::All, |_, a, b| {
                a.0 += b.0;
                Ok(())
            })
            .expect("execute");
        assert_eq!(world.get::<A>(entity).expect("get").expect("A"), &A(7));
        assert_eq!(world.get::<B>(entity).expect("get").expect("B"), &B(5));
        assert_eq!(
            world.component_changed_tick(entity, world.component_index::<B>().expect("B index"),),
            before_b
        );
    }

    #[test]
    fn query2_exact_ids_preserve_order_independent_of_driver() {
        let mut world = world();
        let first = world.spawn().expect("first");
        let second = world.spawn().expect("second");
        for (entity, value) in [(first, 1), (second, 2)] {
            world.insert(entity, A(value)).expect("A");
            world.insert(entity, B(value)).expect("B");
        }
        let spec = QuerySpec::new().exact_ids(
            alloc::vec![second, first],
            crate::query::ExactIdPolicy::SkipUnavailable,
        );
        let ordered = [second, first];
        assert!(
            alloc::format!("{spec:?}").contains(&alloc::format!("exact_ids: Some({ordered:?})"))
        );
        let mut query = world
            .prepare_query2::<A, B>(spec, QueryPolicy::Prepared)
            .expect("prepare");
        let ids: Vec<_> = query
            .iter(&mut world, QueryWindow::All)
            .expect("iter")
            .map(|(entity, _, _)| entity)
            .collect();
        assert_eq!(ids, alloc::vec![second, first]);
        let TraversalSource::Exact { ids: exact } = &query.binding.plan.traversal else {
            panic!("expected exact traversal");
        };
        assert_eq!(alloc::format!("{exact:?}"), alloc::format!("{ids:?}"));
    }

    #[test]
    fn query2_reselects_driver_after_cardinality_crossover_with_stable_cursors() {
        // sparse/sparse
        {
            let mut world = world();
            let first = world.spawn().expect("first");
            for entity in [
                first,
                world.spawn().expect("a2"),
                world.spawn().expect("a3"),
            ] {
                world.insert(entity, A(1)).expect("A");
            }
            world.insert(first, C(1)).expect("C");
            let spec = QuerySpec::new();
            let mut query = world
                .prepare_query2::<A, C>(spec.clone(), QueryPolicy::Prepared)
                .expect("prepare sparse/sparse");
            let c_index = world.component_index::<C>().expect("C index");
            assert!(matches!(
                query.binding.plan.traversal,
                TraversalSource::Sparse { component_index } if component_index == c_index
            ));
            let mut before =
                QueryCursor::from_spec2_start::<A, C>(&mut world, &spec).expect("before cursor");
            for _ in 0..3 {
                let entity = world.spawn().expect("C-only");
                world.insert(entity, C(2)).expect("C-only insert");
            }
            assert_eq!(
                query
                    .iter(&mut world, QueryWindow::Cursor(&mut before))
                    .expect("sparse/sparse before cursor")
                    .count(),
                1
            );
            let a_index = world.component_index::<A>().expect("A index");
            assert!(matches!(
                query.binding.plan.traversal,
                TraversalSource::Sparse { component_index } if component_index == a_index
            ));
            let mut after =
                QueryCursor::from_spec2_start::<A, C>(&mut world, &spec).expect("after cursor");
            assert_eq!(
                query
                    .iter(&mut world, QueryWindow::Cursor(&mut after))
                    .expect("sparse/sparse after cursor")
                    .count(),
                1
            );
        }

        // table/table
        {
            let mut world = world();
            let first = world.spawn().expect("first");
            for entity in [
                first,
                world.spawn().expect("b2"),
                world.spawn().expect("b3"),
            ] {
                world.insert(entity, B(1)).expect("B");
            }
            world.insert(first, D(1)).expect("D");
            let d_only = world.spawn().expect("D-only");
            world.insert(d_only, D(2)).expect("D-only insert");
            let spec = QuerySpec::new();
            let mut query = world
                .prepare_query2::<B, D>(spec.clone(), QueryPolicy::Prepared)
                .expect("prepare table/table");
            let d_index = world.component_index::<D>().expect("D index");
            assert!(matches!(
                query.binding.plan.traversal,
                TraversalSource::Table { component_index } if component_index == d_index
            ));
            let mut before =
                QueryCursor::from_spec2_start::<B, D>(&mut world, &spec).expect("before cursor");
            assert!(query
                .iter(&mut world, QueryWindow::All)
                .expect("D driver skips the D-only archetype")
                .map(|(id, _, _)| id)
                .eq([first]));
            for _ in 0..2 {
                let entity = world.spawn().expect("D-only");
                world.insert(entity, D(2)).expect("D-only insert");
            }
            assert_eq!(
                query
                    .iter(&mut world, QueryWindow::Cursor(&mut before))
                    .expect("table/table before cursor")
                    .count(),
                1
            );
            let b_index = world.component_index::<B>().expect("B index");
            assert!(matches!(
                query.binding.plan.traversal,
                TraversalSource::Table { component_index } if component_index == b_index
            ));
            let mut after =
                QueryCursor::from_spec2_start::<B, D>(&mut world, &spec).expect("after cursor");
            assert_eq!(
                query
                    .iter(&mut world, QueryWindow::Cursor(&mut after))
                    .expect("table/table after cursor")
                    .count(),
                1
            );
        }

        // sparse/table
        {
            let mut world = world();
            let first = world.spawn().expect("first");
            let blocked = world.spawn().expect("blocked");
            for entity in [
                first,
                blocked,
                world.spawn().expect("a2"),
                world.spawn().expect("a3"),
            ] {
                world.insert(entity, A(1)).expect("A");
            }
            world.insert(first, B(5)).expect("B");
            world.insert(blocked, B(6)).expect("B");
            world.insert(blocked, C(1)).expect("exclude from join");
            let b_only = world.spawn().expect("B-only");
            world.insert(b_only, B(7)).expect("B");
            world.insert(b_only, D(1)).expect("B+D archetype");
            world.remove::<D>(b_only).expect("leave B+D empty");
            let spec = QuerySpec::new().without::<C>();
            let mut query = world
                .prepare_query2::<A, B>(spec.clone(), QueryPolicy::Prepared)
                .expect("prepare sparse/table");
            let b_index = world.component_index::<B>().expect("B index");
            assert!(matches!(
                query.binding.plan.traversal,
                TraversalSource::Table { component_index } if component_index == b_index
            ));
            let mut before =
                QueryCursor::from_spec2_start::<A, B>(&mut world, &spec).expect("before cursor");
            assert!(query
                .iter(&mut world, QueryWindow::All)
                .expect("table driver")
                .map(|(id, a, b)| (id, a.0, b.0))
                .eq([(first, 1, 5)]));
            let extra = world.spawn().expect("B-only");
            world.insert(extra, B(2)).expect("B-only insert");
            assert!(query
                .iter(&mut world, QueryWindow::Cursor(&mut before))
                .expect("sparse driver with pre-switch cursor")
                .map(|(id, a, b)| (id, a.0, b.0))
                .eq([(first, 1, 5)]));
            let a_index = world.component_index::<A>().expect("A index");
            assert!(matches!(
                query.binding.plan.traversal,
                TraversalSource::Sparse { component_index } if component_index == a_index
            ));
            let mut after =
                QueryCursor::from_spec2_start::<A, B>(&mut world, &spec).expect("after cursor");
            assert_eq!(
                query
                    .iter(&mut world, QueryWindow::Cursor(&mut after))
                    .expect("sparse/table after cursor")
                    .count(),
                1
            );
        }
    }

    #[test]
    fn mixed_mut_read_covers_all_storage_pairs() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, A(1)).expect("A");
        world.insert(entity, B(2)).expect("B");
        world.insert(entity, C(3)).expect("C");
        world.insert(entity, D(4)).expect("D");

        let mut sparse_sparse = world
            .prepare_query2::<A, C>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("sparse/sparse");
        sparse_sparse
            .for_each_mut_read(&mut world, QueryWindow::All, |_, a, c| {
                a.0 += c.0;
                Ok(())
            })
            .expect("sparse/sparse execute");

        let mut table_sparse = world
            .prepare_query2::<D, C>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("table/sparse");
        table_sparse
            .for_each_mut_read(&mut world, QueryWindow::All, |_, d, c| {
                d.0 += c.0;
                Ok(())
            })
            .expect("table/sparse execute");

        let mut table_table = world
            .prepare_query2::<D, B>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("table/table");
        table_table
            .for_each_mut_read(&mut world, QueryWindow::All, |_, d, b| {
                d.0 += b.0;
                Ok(())
            })
            .expect("table/table execute");

        assert_eq!(world.get::<A>(entity).expect("get").expect("A"), &A(4));
        assert_eq!(world.get::<B>(entity).expect("get").expect("B"), &B(2));
        assert_eq!(world.get::<C>(entity).expect("get").expect("C"), &C(3));
        assert_eq!(world.get::<D>(entity).expect("get").expect("D"), &D(9));
    }

    #[test]
    fn cursor_commits_only_after_full_iteration() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, A(1)).expect("A");
        let spec = QuerySpec::new().changed::<A>();
        let mut query = world
            .prepare_query1::<A>(spec.clone(), QueryPolicy::Prepared)
            .expect("prepare");
        let mut cursor = QueryCursor::from_spec_start::<A>(&mut world, &spec).expect("cursor");
        let before = cursor.since();
        {
            let mut iter = query
                .iter(&mut world, QueryWindow::Cursor(&mut cursor))
                .expect("iter");
            assert!(iter.next().is_some());
        }
        assert_eq!(cursor.since(), before);

        query
            .iter(&mut world, QueryWindow::Cursor(&mut cursor))
            .expect("iter")
            .for_each(drop);
        assert!(cursor.since() > before);
    }

    #[test]
    fn result_policy_rejects_moving_windows() {
        let mut world = world();
        assert!(matches!(
            world.prepare_query1::<A>(QuerySpec::new().changed::<A>(), QueryPolicy::Result,),
            Err(QueryError::MovingChangeWindow)
        ));
    }

    #[test]
    fn query2_cursor_matches_prepared_fingerprint_and_commits() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, A(1)).expect("A");
        world.insert(entity, B(2)).expect("B");
        let spec = QuerySpec::new().changed::<A>();
        let mut query = world
            .prepare_query2::<A, B>(spec.clone(), QueryPolicy::Prepared)
            .expect("prepare");
        let mut cursor = QueryCursor::from_spec2_start::<A, B>(&mut world, &spec).expect("cursor");
        let before = cursor.since();
        assert_eq!(
            query
                .iter(&mut world, QueryWindow::Cursor(&mut cursor))
                .expect("iter")
                .count(),
            1
        );
        assert!(cursor.since() > before);

        let mut wrong = QueryCursor::from_spec_start::<A>(&mut world, &spec).expect("Q1 cursor");
        assert!(matches!(
            query.iter(&mut world, QueryWindow::Cursor(&mut wrong)),
            Err(QueryError::WrongQuery { .. })
        ));
    }

    #[test]
    fn query_window_constructors_resolve_the_requested_window() {
        let mut world = world();
        let spec = QuerySpec::new();
        let plan = world.resolve_query1_plan::<A>(&spec).expect("plan");

        let (since, cursor) = QueryWindow::all()
            .into_parts(&world, plan.fingerprint)
            .expect("all");
        assert_eq!(since, ChangeTick::ZERO);
        assert!(cursor.is_none());

        let requested = ChangeTick::from_raw(17);
        let (since, cursor) = QueryWindow::since(requested)
            .into_parts(&world, plan.fingerprint)
            .expect("since");
        assert_eq!(since, requested);
        assert!(cursor.is_none());

        let mut query_cursor =
            QueryCursor::from_spec_start::<A>(&mut world, &spec).expect("cursor");
        let expected = query_cursor.since();
        let (since, cursor) = QueryWindow::cursor(&mut query_cursor)
            .into_parts(&world, plan.fingerprint)
            .expect("cursor window");
        assert_eq!(since, expected);
        assert!(cursor.is_some());
    }

    #[test]
    fn delta_update_keeps_an_existing_matching_entity_in_place() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, A(1)).expect("A");
        let plan = world
            .resolve_query1_plan::<A>(&QuerySpec::new())
            .expect("plan");
        let mut state = delta_state(&mut world, &plan);
        let before = state.ids.clone();

        update_delta_entity(
            &mut state,
            &world,
            &plan,
            &mut Settled::unvouched(&world, &plan),
            entity,
        );

        assert_eq!(state.ids, before);
        assert_eq!(
            state.reverse[entity.slot() as usize].map(decode_delta_row),
            Some(0)
        );
    }

    #[test]
    fn mutation_executors_commit_query_cursors() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, A(1)).expect("A");
        world.insert(entity, B(2)).expect("B");

        let q1_spec = QuerySpec::new().changed::<A>();
        let mut query1 = world
            .prepare_query1::<A>(q1_spec.clone(), QueryPolicy::Prepared)
            .expect("prepare Q1");
        let mut cursor1 =
            QueryCursor::from_spec_start::<A>(&mut world, &q1_spec).expect("Q1 cursor");
        let before1 = cursor1.since();
        query1
            .for_each_mut(&mut world, QueryWindow::cursor(&mut cursor1), |_, a| {
                a.0 += 1;
                Ok(())
            })
            .expect("Q1 mutation");
        assert!(cursor1.since() > before1);

        let q2_spec = QuerySpec::new().changed::<A>();
        let mut query2 = world
            .prepare_query2::<A, B>(q2_spec.clone(), QueryPolicy::Prepared)
            .expect("prepare Q2");
        let mut mut_mut_cursor =
            QueryCursor::from_spec2_start::<A, B>(&mut world, &q2_spec).expect("mut/mut cursor");
        let mut mut_read_cursor =
            QueryCursor::from_spec2_start::<A, B>(&mut world, &q2_spec).expect("mut/read cursor");
        let before_mut_mut = mut_mut_cursor.since();
        let before_mut_read = mut_read_cursor.since();
        query2
            .for_each_mut_mut(
                &mut world,
                QueryWindow::cursor(&mut mut_mut_cursor),
                |_, a, b| {
                    a.0 += 1;
                    b.0 += 1;
                    Ok(())
                },
            )
            .expect("Q2 mut/mut");
        query2
            .for_each_mut_read(
                &mut world,
                QueryWindow::cursor(&mut mut_read_cursor),
                |_, a, b| {
                    a.0 += b.0;
                    Ok(())
                },
            )
            .expect("Q2 mut/read");
        assert!(mut_mut_cursor.since() > before_mut_mut);
        assert!(mut_read_cursor.since() > before_mut_read);
    }

    #[test]
    fn mut_read_propagates_callback_errors_without_committing_cursor() {
        let mut world = world();
        for _ in 0..3 {
            let entity = world.spawn().expect("spawn");
            world.insert(entity, A(1)).expect("A");
            world.insert(entity, B(2)).expect("B");
        }
        let spec = QuerySpec::new().changed::<A>();
        let mut query = world
            .prepare_query2::<A, B>(spec.clone(), QueryPolicy::Prepared)
            .expect("prepare");
        let mut cursor = QueryCursor::from_spec2_start::<A, B>(&mut world, &spec).expect("cursor");
        let before = cursor.since();
        let start = world.change_tick().raw();
        let mut visited = 0;

        let error = query
            .for_each_mut_read(&mut world, QueryWindow::cursor(&mut cursor), |_, _, _| {
                visited += 1;
                if visited == 2 {
                    Err(QueryError::WrongOwner)
                } else {
                    Ok(())
                }
            })
            .expect_err("callback error");

        assert!(matches!(error, QueryError::WrongOwner));
        assert_eq!(cursor.since(), before);
        assert_eq!(world.change_tick().raw(), start + 2);
    }

    #[test]
    fn prepared_queries_reject_a_foreign_world() {
        let mut owner = world();
        let mut query1 = owner
            .prepare_query1::<A>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("Q1");
        let mut query2 = owner
            .prepare_query2::<A, B>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("Q2");
        let mut foreign = world();

        assert!(matches!(
            query1.iter(&mut foreign, QueryWindow::All),
            Err(QueryError::WrongOwner)
        ));
        assert!(matches!(
            query2.iter(&mut foreign, QueryWindow::All),
            Err(QueryError::WrongOwner)
        ));
    }

    #[test]
    fn traversal_equality_is_variant_and_payload_sensitive() {
        let first = EntityId::from_parts(1, 1);
        let second = EntityId::from_parts(2, 1);

        assert!(same_traversal(&TraversalSource::All, &TraversalSource::All));
        assert!(same_traversal(
            &TraversalSource::Sparse { component_index: 3 },
            &TraversalSource::Sparse { component_index: 3 }
        ));
        assert!(!same_traversal(
            &TraversalSource::Sparse { component_index: 3 },
            &TraversalSource::Sparse { component_index: 4 }
        ));
        assert!(same_traversal(
            &TraversalSource::Table { component_index: 5 },
            &TraversalSource::Table { component_index: 5 }
        ));
        assert!(!same_traversal(
            &TraversalSource::Table { component_index: 5 },
            &TraversalSource::Table { component_index: 6 }
        ));
        assert!(same_traversal(
            &TraversalSource::exact(&[first, second]),
            &TraversalSource::exact(&[first, second])
        ));
        assert!(!same_traversal(
            &TraversalSource::exact(&[first]),
            &TraversalSource::exact(&[second])
        ));
        assert!(!same_traversal(
            &TraversalSource::All,
            &TraversalSource::Sparse { component_index: 0 }
        ));
    }
}
