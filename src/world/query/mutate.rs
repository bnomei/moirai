//! Mutable query traversal across sparse and archetype component storage.
//!
//! Direct row visits require structural filters decidable from the driver and store bits,
//! no added/changed filters, matching runtime component types, and sufficient tick capacity.
//! Other paths first prepare candidate ids, preserving their order.
//! Each acquired mutable component is stamped before its callback;
//! callback errors retain prior writes and issued ticks rather than rolling them back.

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;
use core::any::{type_name, TypeId};

use crate::entity::EntityId;
use crate::query::{KnownRows, QueryEffects, QueryError, QueryParams, QuerySpec};
use crate::storage::{Cells, SlotCells, SparseStore, TypedSparseStorage};
use crate::time::ChangeTick;
use crate::world::World;

use super::collect::{
    collect_query1_entities, collect_query1_entities_into, collect_query2_entities,
};
use super::filter::{
    entity_matches, entity_matches_temporal, validate_exact_ids, RowTest, Rows, Settled,
    WindowTicks,
};
use super::plan::{ResolvedPlan, TraversalSource};

const CHECKED: &str = "the caller checked every type and row";

enum PreparedCandidates<'a> {
    Borrowed(&'a [EntityId]),
    Scratch(&'a [EntityId]),
}

/// Tracks preflighted ticks locally and writes the last issued tick back on drop,
/// including during callback unwinding.
struct Ticks<'a> {
    world: &'a mut ChangeTick,
    last: ChangeTick,
}

impl<'a> Ticks<'a> {
    fn new(world: &'a mut ChangeTick) -> Self {
        let last = *world;
        Self { world, last }
    }
}

impl Drop for Ticks<'_> {
    fn drop(&mut self) {
        *self.world = self.last;
    }
}

/// Calls `visit` with the row and slot of every entity that passes `test`, in row order.
#[inline(always)]
fn visit_passing(
    effects: &mut QueryEffects<'_>,
    test: &RowTest<'_>,
    slots: &[u32],
    mut visit: impl FnMut(&mut QueryEffects<'_>, usize, u32) -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    for (chunk, slots) in slots.chunks(32).enumerate() {
        let mut passing = effects.passing(test, slots);
        while passing != 0 {
            let row = passing.trailing_zeros() as usize;
            passing &= passing - 1;
            visit(effects, chunk * 32 + row, slots[row])?;
        }
    }
    Ok(())
}

/// Stamps and visits rows of one table or sparse store, applying `test` only when `TESTED`.
#[inline(never)]
fn visit_run<const TESTED: bool, T>(
    tick: &mut ChangeTick,
    effects: &mut QueryEffects<'_>,
    test: &RowTest<'_>,
    slots: &[u32],
    mut cells: Cells<'_, T>,
    f: &mut impl FnMut(EntityId, &mut T, &mut QueryEffects<'_>) -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    let mut ticks = Ticks::new(tick);
    if TESTED {
        return visit_passing(effects, test, slots, |effects, row, slot| {
            let value = cells.stamp(row, ticks.last.issue_preflighted());
            f(effects.row_entity(slot), value.expect(CHECKED), effects)
        });
    }
    for (&slot, (value, changed)) in slots.iter().zip(cells.rows()) {
        *changed = ticks.last.issue_preflighted().raw();
        f(effects.row_entity(slot), value, effects)?;
    }
    Ok(())
}

/// Visits matching rows with both components, stamping A and, when `STAMP_B`, B.
struct PairVisitor<'a, const STAMP_B: bool, F> {
    effects: QueryEffects<'a>,
    test: RowTest<'a>,
    f: F,
}

impl<const STAMP_B: bool, F> PairVisitor<'_, STAMP_B, F> {
    #[inline(always)]
    fn visit<A, B>(
        effects: &mut QueryEffects<'_>,
        f: &mut F,
        tick: ChangeTick,
        slot: u32,
        (a, changed_a): (&mut A, &mut u64),
        (b, changed_b): (&mut B, &mut u64),
    ) -> Result<(), QueryError>
    where
        F: FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    {
        *changed_a = tick.raw();
        if STAMP_B {
            *changed_b = tick.raw();
        }
        f(effects.row_entity(slot), a, b, effects)
    }

    #[inline(never)]
    fn table<const TESTED: bool, A, B>(
        &mut self,
        tick: &mut ChangeTick,
        slots: &[u32],
        mut a: Cells<'_, A>,
        mut b: Cells<'_, B>,
    ) -> Result<(), QueryError>
    where
        F: FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    {
        let mut ticks = Ticks::new(tick);
        let Self { effects, test, f } = self;
        if TESTED {
            return visit_passing(effects, test, slots, |effects, row, slot| {
                let (a, b) = (a.row(row).expect(CHECKED), b.row(row).expect(CHECKED));
                Self::visit(effects, f, ticks.last.issue_preflighted(), slot, a, b)
            });
        }
        for ((&slot, a), b) in slots.iter().zip(a.rows()).zip(b.rows()) {
            Self::visit(effects, f, ticks.last.issue_preflighted(), slot, a, b)?;
        }
        Ok(())
    }

    /// Uses A's row order and looks up B by entity slot.
    #[inline(never)]
    fn rows_of_a<const TESTED: bool, A, B>(
        &mut self,
        tick: &mut ChangeTick,
        slots: &[u32],
        mut a: Cells<'_, A>,
        mut b: SlotCells<'_, B>,
    ) -> Result<(), QueryError>
    where
        F: FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    {
        let mut ticks = Ticks::new(tick);
        let Self { effects, test, f } = self;
        if TESTED {
            return visit_passing(effects, test, slots, |effects, row, slot| {
                let Some(b) = b.row(slot) else {
                    return Ok(());
                };
                let a = a.row(row).expect(CHECKED);
                Self::visit(effects, f, ticks.last.issue_preflighted(), slot, a, b)
            });
        }
        for (&slot, a) in slots.iter().zip(a.rows()) {
            if let Some(b) = b.row(slot) {
                Self::visit(effects, f, ticks.last.issue_preflighted(), slot, a, b)?;
            }
        }
        Ok(())
    }

    /// Uses B's row order and looks up A by entity slot.
    #[inline(never)]
    fn rows_of_b<const TESTED: bool, A, B>(
        &mut self,
        tick: &mut ChangeTick,
        slots: &[u32],
        mut b: Cells<'_, B>,
        mut a: SlotCells<'_, A>,
    ) -> Result<(), QueryError>
    where
        F: FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    {
        let mut ticks = Ticks::new(tick);
        let Self { effects, test, f } = self;
        if TESTED {
            return visit_passing(effects, test, slots, |effects, row, slot| {
                let Some(a) = a.row(slot) else {
                    return Ok(());
                };
                let b = b.row(row).expect(CHECKED);
                Self::visit(effects, f, ticks.last.issue_preflighted(), slot, a, b)
            });
        }
        for (&slot, b) in slots.iter().zip(b.rows()) {
            if let Some(a) = a.row(slot) {
                Self::visit(effects, f, ticks.last.issue_preflighted(), slot, a, b)?;
            }
        }
        Ok(())
    }
}

impl PreparedCandidates<'_> {
    fn as_slice(&self) -> &[EntityId] {
        match self {
            Self::Borrowed(ids) | Self::Scratch(ids) => ids,
        }
    }
}

impl World {
    pub(crate) fn for_each_mut<T>(
        &mut self,
        spec: &QuerySpec,
        params: QueryParams<'_>,
        mut f: impl FnMut(EntityId, &mut T) -> Result<(), QueryError>,
    ) -> Result<(), QueryError>
    where
        T: 'static,
    {
        self.for_each_mut_inner(spec, params, |entity, value, _| f(entity, value))
    }

    pub(crate) fn for_each_mut_with_effects<T>(
        &mut self,
        spec: &QuerySpec,
        params: QueryParams<'_>,
        f: impl FnMut(EntityId, &mut T, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError>
    where
        T: 'static,
    {
        self.for_each_mut_inner(spec, params, f)
    }

    pub(crate) fn for_each2_mut<A, B>(
        &mut self,
        spec: &QuerySpec,
        params: QueryParams<'_>,
        mut f: impl FnMut(EntityId, &mut A, &mut B) -> Result<(), QueryError>,
    ) -> Result<(), QueryError>
    where
        A: 'static,
        B: 'static,
    {
        self.for_each2_mut_inner(spec, params, |entity, a, b, _| f(entity, a, b))
    }

    pub(crate) fn for_each2_mut_with_effects<A, B>(
        &mut self,
        spec: &QuerySpec,
        params: QueryParams<'_>,
        f: impl FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError>
    where
        A: 'static,
        B: 'static,
    {
        self.for_each2_mut_inner(spec, params, f)
    }

    fn for_each_mut_inner<T>(
        &mut self,
        spec: &QuerySpec,
        params: QueryParams<'_>,
        f: impl FnMut(EntityId, &mut T, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError>
    where
        T: 'static,
    {
        let mut params = params;
        let plan = self.resolve_query1_plan::<T>(spec)?;
        validate_exact_ids(self, &plan)?;
        self.validate_query_params_caches(&params, &plan)?;
        let captured_now = self.change_tick();
        let since = params.since_tick(plan.fingerprint, self)?;
        let entities = self.resolve_cached_entities(&params, &plan, since, captured_now)?;

        self.visit_mut_batch(plan.primary_index, plan.primary_is_table, &entities, f)?;

        params.commit_cursor(plan.fingerprint, self, captured_now)?;
        Ok(())
    }

    fn for_each2_mut_inner<A, B>(
        &mut self,
        spec: &QuerySpec,
        params: QueryParams<'_>,
        f: impl FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError>
    where
        A: 'static,
        B: 'static,
    {
        let mut params = params;
        let (plan, second_index, second_is_table) = self.resolve_query2_plan::<A, B>(spec)?;
        validate_exact_ids(self, &plan)?;
        if plan.primary_index == second_index {
            return Err(QueryError::DuplicateMutableComponent {
                name: String::from(type_name::<A>()),
            });
        }
        self.validate_query_params_caches(&params, &plan)?;
        let captured_now = self.change_tick();
        let since = params.since_tick(plan.fingerprint, self)?;
        let entities = if params.result_cache.is_some() {
            self.resolve_cached_entities(&params, &plan, since, captured_now)?
        } else if let Some(cache) = params.membership_cache {
            let members: Vec<EntityId> = self.refresh_membership_cache(cache, &plan)?.to_vec();
            let mut settled = Settled::unvouched(self, &plan);
            members
                .into_iter()
                .filter(|&entity| {
                    entity_matches(self, entity, &plan, &mut settled, since, captured_now)
                        && self.entity_has_query2_second(entity, second_index, second_is_table)
                })
                .collect()
        } else {
            collect_query2_entities(
                self,
                &plan,
                since,
                captured_now,
                second_index,
                second_is_table,
            )
        };

        self.visit_two_mut_batch(
            plan.primary_index,
            plan.primary_is_table,
            second_index,
            second_is_table,
            &entities,
            f,
        )?;

        params.commit_cursor(plan.fingerprint, self, captured_now)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_each_mut_resolved<T: 'static>(
        &mut self,
        plan: &super::plan::ResolvedPlan,
        materialized: Option<&[EntityId]>,
        known: KnownRows,
        scratch: &mut Vec<EntityId>,
        since: ChangeTick,
        captured_now: ChangeTick,
        f: impl FnMut(EntityId, &mut T, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        if materialized.is_none() && self.holds::<T>(plan.primary_index) {
            if let Some(test) = self.test_in_place(plan, known, [plan.primary_index; 2]) {
                return self.visit_rows(plan, &test, f);
            }
        }
        let candidates = self.prepared_candidates(plan, materialized, since, captured_now, scratch);
        self.visit_mut_batch(
            plan.primary_index,
            plan.primary_is_table,
            candidates.as_slice(),
            f,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_each2_mut_resolved<A: 'static, B: 'static>(
        &mut self,
        plan: &super::plan::ResolvedPlan,
        second_index: usize,
        second_is_table: bool,
        materialized: Option<&[EntityId]>,
        known: KnownRows,
        scratch: &mut Vec<EntityId>,
        since: ChangeTick,
        captured_now: ChangeTick,
        f: impl FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        if plan.primary_index == second_index {
            return Err(QueryError::DuplicateMutableComponent {
                name: String::from(type_name::<A>()),
            });
        }
        if materialized.is_none()
            && self.holds::<A>(plan.primary_index)
            && self.holds::<B>(second_index)
        {
            let queried = [plan.primary_index, second_index];
            if let Some(test) = self.test_in_place(plan, known, queried) {
                let second = (second_index, second_is_table);
                return self.visit_row_pairs::<true, _, _>(plan, second, known, test, f);
            }
        }
        let candidates = self.prepared_candidates(plan, materialized, since, captured_now, scratch);
        self.visit_two_mut_batch(
            plan.primary_index,
            plan.primary_is_table,
            second_index,
            second_is_table,
            candidates.as_slice(),
            f,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_each2_mut_read_resolved<A: 'static, B: 'static>(
        &mut self,
        plan: &super::plan::ResolvedPlan,
        second_index: usize,
        second_is_table: bool,
        materialized: Option<&[EntityId]>,
        known: KnownRows,
        scratch: &mut Vec<EntityId>,
        since: ChangeTick,
        captured_now: ChangeTick,
        mut f: impl FnMut(EntityId, &mut A, &B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        if plan.primary_index == second_index {
            return Err(QueryError::DuplicateMutableComponent {
                name: String::from(type_name::<A>()),
            });
        }
        if materialized.is_none()
            && self.holds::<A>(plan.primary_index)
            && self.holds::<B>(second_index)
        {
            let queried = [plan.primary_index, second_index];
            if let Some(test) = self.test_in_place(plan, known, queried) {
                let second = (second_index, second_is_table);
                let f = |entity, a: &mut A, b: &mut B, effects: &mut QueryEffects<'_>| {
                    f(entity, a, b, effects)
                };
                return self.visit_row_pairs::<false, _, _>(plan, second, known, test, f);
            }
        }
        let candidates = self.prepared_candidates(plan, materialized, since, captured_now, scratch);
        let entities = candidates.as_slice();
        self.preflight_change_ticks(entities.len())?;
        if entities.is_empty() {
            return Ok(());
        }
        // Store setup can fail on the first row, after that row consumes its tick.
        let first_tick = self.issue_change_tick_query()?;
        self.visit_mut_read_batch(
            plan.primary_index,
            plan.primary_is_table,
            second_index,
            second_is_table,
            entities,
            first_tick,
            f,
        )
    }

    /// Builds a row test when mutation can traverse storage without collecting ids first.
    /// Deferred structural commands keep membership stable throughout the callbacks.
    fn test_in_place<'p>(
        &self,
        plan: &'p ResolvedPlan,
        known: KnownRows,
        queried: [usize; 2],
    ) -> Option<RowTest<'p>> {
        let tables = match plan.traversal {
            TraversalSource::Sparse { .. } => false,
            TraversalSource::Table { .. } => true,
            _ => return None,
        };
        // The row count is unknown here, but no world holds more than u32::MAX entities.
        if self.mutation_poisoned || !self.change_tick.can_advance_n(u32::MAX as usize) {
            return None;
        }
        if known.all_match && !plan.windowed() {
            return Some(RowTest::ANY);
        }
        Settled::row_test(plan, queried, tables)
    }

    /// Checks the registry's component type against `T`, which may have widened since preparation.
    fn holds<T: 'static>(&self, index: usize) -> bool {
        self.registry.type_id_for_index(index) == Some(TypeId::of::<T>())
    }

    #[inline(never)]
    fn visit_rows<T: 'static>(
        &mut self,
        plan: &ResolvedPlan,
        test: &RowTest<'_>,
        mut f: impl FnMut(EntityId, &mut T, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let owner = self.owner_token();
        let mut effects = QueryEffects::from_parts(
            &mut self.command_queue,
            &mut self.allocator,
            &mut self.events,
            &self.run_guard,
            owner,
        );
        let tick = &mut self.change_tick;
        let mut visit = |slots: &[u32], cells: Cells<'_, T>| {
            if test.is_any() {
                visit_run::<false, _>(tick, &mut effects, test, slots, cells, &mut f)
            } else {
                visit_run::<true, _>(tick, &mut effects, test, slots, cells, &mut f)
            }
        };
        if !plan.primary_is_table {
            let store = self.sparse_stores[plan.primary_index].typed_mut::<T>();
            let (slots, cells) = store.expect(CHECKED).rows_mut();
            return visit(slots, cells);
        }
        for table in self.archetypes.tables_mut(&plan.terms) {
            visit(table.slots, table.column(plan.primary_index))?;
        }
        Ok(())
    }

    /// Visits matching driver rows with both components; only `STAMP_B` marks B changed.
    #[inline(never)]
    fn visit_row_pairs<const STAMP_B: bool, A: 'static, B: 'static>(
        &mut self,
        plan: &ResolvedPlan,
        (index_b, second_is_table): (usize, bool),
        known: KnownRows,
        test: RowTest<'_>,
        f: impl FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let owner = self.owner_token();
        let mut visitor = PairVisitor::<STAMP_B, _> {
            effects: QueryEffects::from_parts(
                &mut self.command_queue,
                &mut self.allocator,
                &mut self.events,
                &self.run_guard,
                owner,
            ),
            test,
            f,
        };
        let tick = &mut self.change_tick;
        let index_a = plan.primary_index;
        let stores = &mut self.sparse_stores;
        let archetypes = &mut self.archetypes;
        let tables = matches!(plan.traversal, TraversalSource::Table { .. });
        match (plan.primary_is_table, second_is_table) {
            (true, true) => {
                for table in archetypes.tables_mut(&plan.terms) {
                    let slots = table.slots;
                    let (a, b) = table.column_pair::<A, B>(index_a, index_b);
                    if test.is_any() {
                        visitor.table::<false, _, _>(tick, slots, a, b)?;
                    } else {
                        visitor.table::<true, _, _>(tick, slots, a, b)?;
                    }
                }
                Ok(())
            }
            (false, false) => {
                let (a, b) = split_sparse_stores_mut::<A, B>(stores, index_a, index_b)?;
                let a_drives = matches!(plan.traversal, TraversalSource::Sparse { component_index } if component_index == index_a);
                if known.aligned {
                    let ((slots_a, a), (slots_b, b)) = (a.rows_mut(), b.rows_mut());
                    let rows = slots_a.len().min(slots_b.len());
                    debug_assert_eq!(slots_a[..rows], slots_b[..rows]);
                    let slots = if a_drives { slots_a } else { slots_b };
                    if test.is_any() {
                        visitor.table::<false, _, _>(tick, slots, a, b)
                    } else {
                        visitor.table::<true, _, _>(tick, slots, a, b)
                    }
                } else if a_drives {
                    let (slots, rows) = a.rows_mut();
                    if test.is_any() {
                        visitor.rows_of_a::<false, _, _>(tick, slots, rows, b.by_slot_mut())
                    } else {
                        visitor.rows_of_a::<true, _, _>(tick, slots, rows, b.by_slot_mut())
                    }
                } else {
                    let (slots, rows) = b.rows_mut();
                    if test.is_any() {
                        visitor.rows_of_b::<false, _, _>(tick, slots, rows, a.by_slot_mut())
                    } else {
                        visitor.rows_of_b::<true, _, _>(tick, slots, rows, a.by_slot_mut())
                    }
                }
            }
            (true, false) => {
                let b = stores[index_b].typed_mut::<B>().expect(CHECKED);
                if tables {
                    for table in archetypes.tables_mut(&plan.terms) {
                        let (slots, rows) = (table.slots, table.column::<A>(index_a));
                        if test.is_any() {
                            visitor.rows_of_a::<false, _, _>(tick, slots, rows, b.by_slot_mut())?;
                        } else {
                            visitor.rows_of_a::<true, _, _>(tick, slots, rows, b.by_slot_mut())?;
                        }
                    }
                    Ok(())
                } else {
                    let (slots, rows) = b.rows_mut();
                    let mut ticks = Ticks::new(tick);
                    archetypes.visit_slots(index_a, slots, rows, |slot, b, a: (&mut A, _)| {
                        if !test.is_any() && visitor.effects.passing(&test, &[slot]) == 0 {
                            return Ok(());
                        }
                        let PairVisitor { effects, f, .. } = &mut visitor;
                        let tick = ticks.last.issue_preflighted();
                        PairVisitor::<STAMP_B, _>::visit(effects, f, tick, slot, a, b)
                    })
                }
            }
            (false, true) => {
                let a = stores[index_a].typed_mut::<A>().expect(CHECKED);
                if tables {
                    for table in archetypes.tables_mut(&plan.terms) {
                        let (slots, rows) = (table.slots, table.column::<B>(index_b));
                        if test.is_any() {
                            visitor.rows_of_b::<false, _, _>(tick, slots, rows, a.by_slot_mut())?;
                        } else {
                            visitor.rows_of_b::<true, _, _>(tick, slots, rows, a.by_slot_mut())?;
                        }
                    }
                    Ok(())
                } else {
                    let (slots, rows) = a.rows_mut();
                    let mut ticks = Ticks::new(tick);
                    archetypes.visit_slots(index_b, slots, rows, |slot, a, b: (&mut B, _)| {
                        if !test.is_any() && visitor.effects.passing(&test, &[slot]) == 0 {
                            return Ok(());
                        }
                        let PairVisitor { effects, f, .. } = &mut visitor;
                        let tick = ticks.last.issue_preflighted();
                        PairVisitor::<STAMP_B, _>::visit(effects, f, tick, slot, a, b)
                    })
                }
            }
        }
    }

    /// Borrows structurally validated ids when possible, otherwise collects into reusable scratch.
    /// Temporal filtering uses the captured pre-mutation window and preserves candidate order.
    fn prepared_candidates<'a>(
        &self,
        plan: &'a super::plan::ResolvedPlan,
        materialized: Option<&'a [EntityId]>,
        since: ChangeTick,
        captured_now: ChangeTick,
        scratch: &'a mut Vec<EntityId>,
    ) -> PreparedCandidates<'a> {
        if self.window_is_empty(plan, since, captured_now) {
            return PreparedCandidates::Borrowed(&[]);
        }
        let Some(ids) = materialized else {
            if let super::plan::TraversalSource::Exact { ids } = &plan.traversal {
                if plan.exact_id_policy == Some(crate::query::ExactIdPolicy::ErrorOnUnavailable)
                    && !plan.windowed()
                {
                    // Strict availability was checked before this batch acquired its rows.
                    return PreparedCandidates::Borrowed(ids.ordered());
                }
            }
            collect_query1_entities_into(self, plan, since, captured_now, scratch);
            return PreparedCandidates::Scratch(scratch);
        };
        if !plan.windowed() {
            return PreparedCandidates::Borrowed(ids);
        }
        scratch.clear();
        let (rows, window) = (Rows::Live(ids), (since, captured_now));
        let ticks = self.window_ticks(plan, rows, None);
        if matches!(ticks, WindowTicks::Unknown) {
            scratch.extend(ids.iter().copied().filter(|&entity| {
                entity_matches_temporal(self, entity, plan, since, captured_now)
            }));
        }
        let mut found = self.next_in_window(ticks, rows, 0, &window);
        while found.rows != 0 {
            let end = found.end;
            while let Some(row) = found.pop() {
                scratch.push(ids[row]);
            }
            found = self.next_in_window(ticks, rows, end, &window);
        }
        PreparedCandidates::Scratch(scratch)
    }

    pub(crate) fn resolve_cached_entities(
        &mut self,
        params: &QueryParams<'_>,
        plan: &super::plan::ResolvedPlan,
        since: ChangeTick,
        captured_now: ChangeTick,
    ) -> Result<Vec<EntityId>, QueryError> {
        if let Some(cache) = params.membership_cache {
            let members: Vec<EntityId> = self.refresh_membership_cache(cache, plan)?.to_vec();
            let mut settled = Settled::unvouched(self, plan);
            return Ok(members
                .into_iter()
                .filter(|&entity| {
                    entity_matches(self, entity, plan, &mut settled, since, captured_now)
                })
                .collect());
        }
        if let Some(cache) = params.result_cache {
            return Ok(self
                .refresh_result_cache(cache, plan, since, captured_now)?
                .to_vec());
        }
        Ok(collect_query1_entities(self, plan, since, captured_now))
    }

    pub(crate) fn entity_has_query2_second(
        &self,
        entity: EntityId,
        second_index: usize,
        second_is_table: bool,
    ) -> bool {
        if second_is_table {
            self.archetypes.has_component(entity, second_index as u32)
        } else {
            self.allocator
                .stores()
                .contains(entity.slot(), second_index)
        }
    }

    pub(crate) fn sparse_dense_slots(&self, index: usize) -> Option<&[u32]> {
        self.sparse_stores
            .get(index)
            .map(|store| store.dense_slots())
    }

    pub(crate) fn preflight_change_ticks(&self, count: usize) -> Result<(), QueryError> {
        if self.mutation_poisoned {
            return Err(QueryError::BorrowConflict {
                detail: String::from("world mutation is poisoned"),
            });
        }
        if !self.change_tick.can_advance_n(count) {
            return Err(QueryError::BorrowConflict {
                detail: String::from("insufficient change ticks for query mutation"),
            });
        }
        Ok(())
    }

    pub(crate) fn issue_change_tick_query(&mut self) -> Result<ChangeTick, QueryError> {
        self.issue_change_tick()
            .map_err(|_| QueryError::BorrowConflict {
                detail: String::from("change tick exhausted during query mutation"),
            })
    }

    fn visit_mut_batch<T: 'static>(
        &mut self,
        index: usize,
        is_table: bool,
        entities: &[EntityId],
        mut f: impl FnMut(EntityId, &mut T, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.preflight_change_ticks(entities.len())?;
        let Some((&first, rest)) = entities.split_first() else {
            return Ok(());
        };
        // The first attempted row consumes a tick even if store setup fails.
        let first_tick = self.issue_change_tick_query()?;
        let owner = self.owner_token();
        let mut effects = QueryEffects::from_parts(
            &mut self.command_queue,
            &mut self.allocator,
            &mut self.events,
            &self.run_guard,
            owner,
        );
        let mut ticks = Ticks::new(&mut self.change_tick);
        let mut rows = core::iter::once((first, first_tick)).chain(rest.iter().map(|&entity| {
            // Preflight covered every row.
            (entity, ticks.last.issue_preflighted())
        }));
        if is_table {
            return self.archetypes.visit_cells::<true, _, _>(
                index as u32,
                rows,
                |entity, _, value| {
                    let value = value.ok_or_else(|| missing::<T>(entity))?;
                    f(entity, value, &mut effects)
                },
            );
        }
        let store = self
            .sparse_stores
            .get_mut(index)
            .and_then(|store| store.typed_mut::<T>())
            .ok_or_else(|| wrong_storage(index))?;
        let mut store = store.by_slot_mut();
        rows.try_for_each(|(entity, tick)| {
            let value = store
                .stamp(entity.slot(), tick)
                .ok_or_else(|| missing::<T>(entity))?;
            f(entity, value, &mut effects)
        })
    }

    fn visit_two_mut_batch<A: 'static, B: 'static>(
        &mut self,
        primary_index: usize,
        primary_is_table: bool,
        second_index: usize,
        second_is_table: bool,
        entities: &[EntityId],
        mut f: impl FnMut(EntityId, &mut A, &mut B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        self.preflight_change_ticks(entities.len())?;
        let Some((&first, rest)) = entities.split_first() else {
            return Ok(());
        };
        // The first attempted row consumes a tick even if store setup fails.
        let first_tick = self.issue_change_tick_query()?;
        let owner = self.owner_token();
        let mut effects = QueryEffects::from_parts(
            &mut self.command_queue,
            &mut self.allocator,
            &mut self.events,
            &self.run_guard,
            owner,
        );
        let mut ticks = Ticks::new(&mut self.change_tick);
        let mut rows = core::iter::once((first, first_tick)).chain(rest.iter().map(|&entity| {
            // Preflight covered every row.
            (entity, ticks.last.issue_preflighted())
        }));

        match (primary_is_table, second_is_table) {
            (false, false) => {
                let (store_a, store_b) = split_sparse_stores_mut::<A, B>(
                    &mut self.sparse_stores,
                    primary_index,
                    second_index,
                )?;
                let (mut store_a, mut store_b) = (store_a.by_slot_mut(), store_b.by_slot_mut());
                rows.try_for_each(|(entity, tick)| {
                    let a = store_a
                        .stamp(entity.slot(), tick)
                        .ok_or_else(|| missing::<A>(entity))?;
                    let b = store_b
                        .stamp(entity.slot(), tick)
                        .ok_or_else(|| missing::<B>(entity))?;
                    f(entity, a, b, &mut effects)
                })
            }
            (true, true) => self.archetypes.visit_pairs::<true, _, _, _>(
                (primary_index as u32, second_index as u32),
                rows,
                missing_table_pair,
                |entity, a, b| f(entity, a, b, &mut effects),
            ),
            (false, true) => {
                let store = self
                    .sparse_stores
                    .get_mut(primary_index)
                    .and_then(|store| store.typed_mut::<A>())
                    .ok_or_else(|| wrong_storage(primary_index))?;
                let mut store = store.by_slot_mut();
                self.archetypes.visit_cells::<true, _, _>(
                    second_index as u32,
                    rows,
                    |entity, tick, value| {
                        let a = store
                            .stamp(entity.slot(), tick)
                            .ok_or_else(|| missing::<A>(entity))?;
                        let b = value.ok_or_else(|| missing::<B>(entity))?;
                        f(entity, a, b, &mut effects)
                    },
                )
            }
            (true, false) => {
                let store = self
                    .sparse_stores
                    .get_mut(second_index)
                    .and_then(|store| store.typed_mut::<B>())
                    .ok_or_else(|| wrong_storage(second_index))?;
                let mut store = store.by_slot_mut();
                self.archetypes.visit_cells::<true, _, _>(
                    primary_index as u32,
                    rows,
                    |entity, tick, value| {
                        let a = value.ok_or_else(|| missing::<A>(entity))?;
                        let b = store
                            .stamp(entity.slot(), tick)
                            .ok_or_else(|| missing::<B>(entity))?;
                        f(entity, a, b, &mut effects)
                    },
                )
            }
        }
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn visit_mut_read<A, B>(
        &mut self,
        primary_index: usize,
        primary_is_table: bool,
        second_index: usize,
        second_is_table: bool,
        entity: EntityId,
        tick: ChangeTick,
        mut f: impl FnMut(&mut A, &B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError>
    where
        A: 'static,
        B: 'static,
    {
        self.visit_mut_read_batch(
            primary_index,
            primary_is_table,
            second_index,
            second_is_table,
            &[entity],
            tick,
            |_, a, b, effects| f(a, b, effects),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_mut_read_batch<A: 'static, B: 'static>(
        &mut self,
        primary_index: usize,
        primary_is_table: bool,
        second_index: usize,
        second_is_table: bool,
        entities: &[EntityId],
        first_tick: ChangeTick,
        mut f: impl FnMut(EntityId, &mut A, &B, &mut QueryEffects<'_>) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let run_guard = &self.run_guard;
        let owner = self.owner_token();
        let command_queue = &mut self.command_queue;
        let allocator = &mut self.allocator;
        let events = &mut self.events;
        let mut effects =
            QueryEffects::from_parts(command_queue, allocator, events, run_guard, owner);
        let mut visit = |entity, a: &mut A, b: &B| f(entity, a, b, &mut effects);
        let mut first_tick = Some(first_tick);
        let mut ticks = Ticks::new(&mut self.change_tick);
        let mut rows = entities.iter().map(|&entity| {
            // Preflight covered every row.
            let tick = first_tick.take();
            let tick = tick.unwrap_or_else(|| ticks.last.issue_preflighted());
            (entity, tick)
        });

        match (primary_is_table, second_is_table) {
            (false, false) => {
                let (store_a, store_b) = split_sparse_stores_mut_read::<A, B>(
                    &mut self.sparse_stores,
                    primary_index,
                    second_index,
                )?;
                let (mut store_a, store_b) = (store_a.by_slot_mut(), store_b.by_slot());
                rows.try_for_each(|(entity, tick)| {
                    let a = store_a
                        .stamp(entity.slot(), tick)
                        .ok_or_else(|| missing::<A>(entity))?;
                    let b = store_b
                        .get(entity.slot())
                        .ok_or_else(|| missing::<B>(entity))?;
                    visit(entity, a, b)
                })
            }
            (true, true) => self.archetypes.visit_pairs::<false, _, _, _>(
                (primary_index as u32, second_index as u32),
                rows,
                missing_table_pair,
                |entity, a, b: &mut B| visit(entity, a, b),
            ),
            (false, true) => {
                let store = self
                    .sparse_stores
                    .get_mut(primary_index)
                    .and_then(|store| store.typed_mut::<A>())
                    .ok_or_else(|| wrong_storage(primary_index))?;
                let mut store = store.by_slot_mut();
                self.archetypes.visit_cells::<false, _, _>(
                    second_index as u32,
                    rows,
                    |entity, tick, value| {
                        let a = store
                            .stamp(entity.slot(), tick)
                            .ok_or_else(|| missing::<A>(entity))?;
                        let b = value.ok_or_else(|| missing::<B>(entity))?;
                        visit(entity, a, b)
                    },
                )
            }
            (true, false) => {
                let store = self
                    .sparse_stores
                    .get(second_index)
                    .and_then(|store| store.typed::<B>())
                    .ok_or_else(|| missing::<B>(entities[0]))?;
                let store = store.by_slot();
                self.archetypes.visit_cells::<true, _, _>(
                    primary_index as u32,
                    rows,
                    |entity, _, value| {
                        let b = store
                            .get(entity.slot())
                            .ok_or_else(|| missing::<B>(entity))?;
                        let a = value.ok_or_else(|| missing::<A>(entity))?;
                        visit(entity, a, b)
                    },
                )
            }
        }
    }
}

fn missing<T>(entity: EntityId) -> QueryError {
    missing_component(entity, type_name::<T>())
}

#[cold]
#[inline(never)]
fn missing_component(entity: EntityId, name: &'static str) -> QueryError {
    QueryError::TraversalAborted {
        entity,
        detail: alloc::format!("entity missing {name}"),
    }
}

#[cold]
#[inline(never)]
fn missing_table_pair(entity: EntityId) -> QueryError {
    QueryError::TraversalAborted {
        entity,
        detail: String::from("entity missing query2 table components"),
    }
}

#[cold]
#[inline(never)]
fn wrong_storage(index: usize) -> QueryError {
    QueryError::WrongStorageKind {
        name: alloc::format!("component {index}"),
    }
}

#[allow(clippy::needless_lifetimes)]
fn split_sparse_stores_mut<'a, A: 'static, B: 'static>(
    stores: &'a mut [SparseStore],
    index_a: usize,
    index_b: usize,
) -> Result<(&'a mut TypedSparseStorage<A>, &'a mut TypedSparseStorage<B>), QueryError> {
    if index_a == index_b {
        return Err(QueryError::DuplicateMutableComponent {
            name: String::from("duplicate sparse component index"),
        });
    }
    if index_a < index_b {
        let (left, right) = stores.split_at_mut(index_b);
        let a = left[index_a]
            .typed_mut::<A>()
            .ok_or_else(|| wrong_storage(index_a))?;
        let b = right[0]
            .typed_mut::<B>()
            .ok_or_else(|| wrong_storage(index_b))?;
        Ok((a, b))
    } else {
        let (left, right) = stores.split_at_mut(index_a);
        let b = left[index_b]
            .typed_mut::<B>()
            .ok_or_else(|| wrong_storage(index_b))?;
        let a = right[0]
            .typed_mut::<A>()
            .ok_or_else(|| wrong_storage(index_a))?;
        Ok((a, b))
    }
}

#[allow(clippy::needless_lifetimes)]
fn split_sparse_stores_mut_read<'a, A: 'static, B: 'static>(
    stores: &'a mut [SparseStore],
    index_a: usize,
    index_b: usize,
) -> Result<(&'a mut TypedSparseStorage<A>, &'a TypedSparseStorage<B>), QueryError> {
    if index_a == index_b {
        return Err(QueryError::DuplicateMutableComponent {
            name: String::from("duplicate sparse component index"),
        });
    }
    if index_a < index_b {
        let (left, right) = stores.split_at_mut(index_b);
        let a = left[index_a]
            .typed_mut::<A>()
            .ok_or_else(|| wrong_storage(index_a))?;
        let b = right[0]
            .typed::<B>()
            .ok_or_else(|| wrong_storage(index_b))?;
        Ok((a, b))
    } else {
        let (left, right) = stores.split_at_mut(index_a);
        let b = left[index_b]
            .typed::<B>()
            .ok_or_else(|| wrong_storage(index_b))?;
        let a = right[0]
            .typed_mut::<A>()
            .ok_or_else(|| wrong_storage(index_a))?;
        Ok((a, b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::query::{QueryPolicy, QueryWindow};
    use crate::time::ChangeTick;
    use crate::world::{WorldBuilder, WorldError};

    fn noop_visit_two<A, B>(
        _: EntityId,
        _: &mut A,
        _: &mut B,
        _: &mut QueryEffects<'_>,
    ) -> Result<(), QueryError> {
        Ok(())
    }

    fn noop_for_each2<A, B>(_: EntityId, _: &mut A, _: &mut B) -> Result<(), QueryError> {
        Ok(())
    }

    fn noop_for_each2_mut_read_effects<A, B>(
        _: EntityId,
        _: &mut A,
        _: &B,
        _: &mut QueryEffects<'_>,
    ) -> Result<(), QueryError> {
        Ok(())
    }

    fn noop_visit_mut_read<A, B>(
        _: &mut A,
        _: &B,
        _: &mut QueryEffects<'_>,
    ) -> Result<(), QueryError> {
        Ok(())
    }

    #[derive(Clone, Copy)]
    struct Pos(i32);

    #[derive(Clone, Copy)]
    struct Vel(i32);

    #[derive(Clone, Copy)]
    struct TableComp(i32);

    fn sparse_world() -> World {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Pos>(ComponentOptions::sparse())
            .expect("pos");
        builder
            .register_component::<Vel>(ComponentOptions::sparse())
            .expect("vel");
        builder.build().expect("build")
    }

    fn mixed_world() -> World {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Pos>(ComponentOptions::sparse())
            .expect("pos");
        builder
            .register_component::<TableComp>(ComponentOptions::table())
            .expect("table");
        builder.build().expect("build")
    }

    #[test]
    fn issue_change_tick_query_maps_exhaustion() {
        let mut world = sparse_world();
        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX));
        assert!(matches!(
            world.issue_change_tick_query(),
            Err(QueryError::BorrowConflict { detail })
                if detail.contains("change tick exhausted")
        ));
    }

    #[test]
    fn preflight_rejects_poisoned_world() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("seed");
        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX - 1));
        world.insert(entity, Pos(2)).expect("consume");
        assert!(matches!(
            world.insert(entity, Pos(3)),
            Err(WorldError::ChangeTickExhausted)
        ));
        assert!(world.is_mutation_poisoned());
        assert!(matches!(
            world.preflight_change_ticks(1),
            Err(QueryError::BorrowConflict { detail })
                if detail.contains("world mutation is poisoned")
        ));
    }

    #[test]
    fn prepared_mutation_rejects_poisoned_world() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("seed");
        let mut query = world
            .prepare_query1::<Pos>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("prepare");

        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX - 1));
        world.insert(entity, Pos(2)).expect("consume last tick");
        assert!(matches!(
            world.insert(entity, Pos(3)),
            Err(WorldError::ChangeTickExhausted)
        ));

        assert!(matches!(
            query.for_each_mut(&mut world, QueryWindow::All, |_, _| Ok(())),
            Err(QueryError::BorrowConflict { detail })
                if detail.contains("world mutation is poisoned")
        ));
    }

    #[test]
    fn prepared_pair_mutation_preflights_all_change_ticks() {
        let mut world = sparse_world();
        let a = world.spawn().expect("a");
        let b = world.spawn().expect("b");
        world.insert(a, Pos(1)).expect("a pos");
        world.insert(a, Vel(1)).expect("a vel");
        world.insert(b, Pos(2)).expect("b pos");
        world.insert(b, Vel(2)).expect("b vel");
        let mut query = world
            .prepare_query2::<Pos, Vel>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("prepare");

        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX - 1));

        assert!(matches!(
            query.for_each_mut_mut(&mut world, QueryWindow::All, |_, _, _| Ok(())),
            Err(QueryError::BorrowConflict { detail })
                if detail.contains("insufficient change ticks for query mutation")
        ));
        assert_eq!(world.get::<Pos>(a).expect("get").expect("present").0, 1);
    }

    #[test]
    fn entity_has_query2_second_sparse_and_table() {
        let mut world = mixed_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("sparse");
        world.insert(entity, TableComp(2)).expect("table");
        let pos_index = world.component_index::<Pos>().expect("pos");
        let table_index = world.component_index::<TableComp>().expect("table");
        assert!(world.entity_has_query2_second(entity, pos_index, false));
        assert!(world.entity_has_query2_second(entity, table_index, true));
        assert!(!world.entity_has_query2_second(entity, table_index, false));
    }

    #[test]
    fn sparse_dense_slots_returns_dense_indices() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("insert");
        let index = world.component_index::<Pos>().expect("index");
        let slots = world.sparse_dense_slots(index).expect("slots");
        assert_eq!(slots.len(), 1);
    }

    #[test]
    fn resolve_cached_entities_without_cache_collects_live() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("insert");
        let plan = world
            .resolve_query1_plan::<Pos>(&QuerySpec::new())
            .expect("plan");
        let params = QueryParams::new();
        let now = world.change_tick();
        let entities = world
            .resolve_cached_entities(&params, &plan, now, now)
            .expect("entities");
        assert_eq!(entities.len(), 1);
    }

    #[test]
    fn visit_two_mut_sparse_sparse_missing_second_aborts() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos");
        let complete = world.spawn().expect("spawn");
        world.insert(complete, Pos(2)).expect("pos");
        world.insert(complete, Vel(3)).expect("vel");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let vel_idx = world.component_index::<Vel>().expect("vel");
        let tick = world.change_tick().raw();
        let mut visited = Vec::new();
        assert!(matches!(
            world.visit_two_mut_batch::<Pos, Vel>(
                pos_idx,
                false,
                vel_idx,
                false,
                &[complete, entity, complete],
                |id, _, _, _| { visited.push(id); Ok(()) }
            ),
            Err(QueryError::TraversalAborted { entity: id, .. }) if id == entity
        ));
        assert_eq!(visited.as_slice(), &[complete]);
        assert_eq!(world.change_tick().raw(), tick + 2);
        let first_tick = Some(ChangeTick::from_raw(tick + 1));
        assert_eq!(world.component_changed_tick(complete, pos_idx), first_tick);
        assert_eq!(world.component_changed_tick(complete, vel_idx), first_tick);
        assert_eq!(
            world.component_changed_tick(entity, pos_idx),
            Some(world.change_tick())
        );
    }

    #[test]
    fn visit_two_mut_mixed_table_sparse_paths_mutate() {
        let mut world = mixed_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("sparse");
        world.insert(entity, TableComp(4)).expect("table");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let table_idx = world.component_index::<TableComp>().expect("table");

        world
            .visit_two_mut_batch::<Pos, TableComp>(
                pos_idx,
                false,
                table_idx,
                true,
                &[entity],
                |_, pos, table, _| {
                    pos.0 += table.0;
                    Ok(())
                },
            )
            .expect("sparse primary");
        assert_eq!(
            world.get::<Pos>(entity).expect("get").expect("present").0,
            5
        );

        world
            .visit_two_mut_batch::<TableComp, Pos>(
                table_idx,
                true,
                pos_idx,
                false,
                &[entity],
                |_, table, pos, _| {
                    table.0 = pos.0;
                    Ok(())
                },
            )
            .expect("table primary");
        assert_eq!(
            world
                .get::<TableComp>(entity)
                .expect("get")
                .expect("present")
                .0,
            5
        );
    }

    #[derive(Clone, Copy)]
    struct Tag;

    fn tag_world() -> (World, crate::component::ComponentId) {
        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Tag>(ComponentOptions::tag())
            .expect("tag");
        (builder.build().expect("build"), tag)
    }

    #[test]
    fn visit_sparse_mut_wrong_storage_kind_and_missing_entity() {
        let (mut world, tag) = tag_world();
        let entity = world.spawn().expect("spawn");
        world.add_tag(entity, &tag).expect("tag");
        let tag_idx = tag.index();
        let tick = world.change_tick();
        world
            .visit_mut_batch::<Pos>(tag_idx, false, &[], |_, _, _| unreachable!())
            .expect("empty traversal does not resolve the store");
        assert_eq!(world.change_tick(), tick);
        assert!(matches!(
            world.visit_mut_batch::<Pos>(
                tag_idx,
                false,
                &[entity, entity],
                |_, _, _| unreachable!()
            ),
            Err(QueryError::WrongStorageKind { .. })
        ));
        assert_eq!(world.change_tick().raw(), tick.raw() + 1);

        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        assert!(matches!(
            world.visit_mut_batch::<Pos>(pos_idx, false, &[entity], |_, _, _| Ok(())),
            Err(QueryError::TraversalAborted { .. })
        ));
    }

    #[test]
    fn visit_table_mut_missing_component_aborts() {
        let mut world = mixed_world();
        let entity = world.spawn().expect("spawn");
        let table_idx = world.component_index::<TableComp>().expect("table");
        assert!(matches!(
            world.visit_mut_batch::<TableComp>(table_idx, true, &[entity], |_, _, _| Ok(())),
            Err(QueryError::TraversalAborted { .. })
        ));
    }

    #[test]
    fn visit_two_mut_sparse_sparse_missing_primary_aborts() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Vel(1)).expect("vel only");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let vel_idx = world.component_index::<Vel>().expect("vel");
        assert!(matches!(
            world.visit_two_mut_batch::<Pos, Vel>(
                pos_idx,
                false,
                vel_idx,
                false,
                &[entity],
                noop_visit_two
            ),
            Err(QueryError::TraversalAborted { .. })
        ));
    }

    #[test]
    fn visit_two_mut_table_table_missing_component_aborts() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Pos>(ComponentOptions::table())
            .expect("pos");
        builder
            .register_component::<Vel>(ComponentOptions::table())
            .expect("vel");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos only");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let vel_idx = world.component_index::<Vel>().expect("vel");
        assert!(matches!(
            world.visit_two_mut_batch::<Pos, Vel>(
                pos_idx,
                true,
                vel_idx,
                true,
                &[entity],
                noop_visit_two
            ),
            Err(QueryError::TraversalAborted { .. })
        ));
    }

    #[test]
    fn visit_two_mut_mixed_paths_abort_on_missing_components() {
        let mut world = mixed_world();
        let sparse_only = world.spawn().expect("sparse");
        world.insert(sparse_only, Pos(1)).expect("pos");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let table_idx = world.component_index::<TableComp>().expect("table");
        assert!(matches!(
            world.visit_two_mut_batch::<Pos, TableComp>(
                pos_idx,
                false,
                table_idx,
                true,
                &[sparse_only],
                noop_visit_two
            ),
            Err(QueryError::TraversalAborted { .. })
        ));

        let mut world = mixed_world();
        let table_only = world.spawn().expect("table");
        world.insert(table_only, TableComp(2)).expect("table");
        assert!(matches!(
            world.visit_two_mut_batch::<TableComp, Pos>(
                table_idx,
                true,
                pos_idx,
                false,
                &[table_only],
                noop_visit_two
            ),
            Err(QueryError::TraversalAborted { .. })
        ));
    }

    #[test]
    fn visit_two_mut_sparse_primary_missing_on_table_only_entity_aborts() {
        let mut world = mixed_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, TableComp(9)).expect("table only");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let table_idx = world.component_index::<TableComp>().expect("table");
        assert!(matches!(
            world.visit_two_mut_batch::<Pos, TableComp>(pos_idx, false, table_idx, true, &[entity], noop_visit_two),
            Err(QueryError::TraversalAborted { detail, .. }) if detail.contains("Pos")
        ));
    }

    fn pos_and_tag_world() -> (World, usize, usize) {
        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Tag>(ComponentOptions::tag())
            .expect("tag");
        builder
            .register_component::<Pos>(ComponentOptions::sparse())
            .expect("pos");
        let world = builder.build().expect("build");
        let tag_idx = tag.index();
        let pos_idx = world.component_index::<Pos>().expect("pos");
        (world, tag_idx, pos_idx)
    }

    #[test]
    fn visit_two_mut_mixed_sparse_paths_reject_tag_storage() {
        let (mut world, tag_idx, pos_idx) = pos_and_tag_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos");
        assert!(matches!(
            world.visit_two_mut_batch::<Pos, Tag>(
                pos_idx,
                false,
                tag_idx,
                false,
                &[entity],
                noop_visit_two
            ),
            Err(QueryError::WrongStorageKind { .. })
        ));

        let mut world = mixed_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, TableComp(1)).expect("table");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let table_idx = world.component_index::<TableComp>().expect("table");
        assert!(matches!(
            world.visit_two_mut_batch::<TableComp, Pos>(
                table_idx,
                true,
                pos_idx,
                false,
                &[entity],
                noop_visit_two
            ),
            Err(QueryError::TraversalAborted { .. })
        ));
    }

    #[test]
    fn split_sparse_stores_mut_rejects_wrong_types_and_duplicate_index() {
        let (mut world, tag_idx, pos_idx) = pos_and_tag_world();
        let stores = &mut world.sparse_stores;
        assert!(matches!(
            split_sparse_stores_mut::<Pos, Pos>(stores, pos_idx, pos_idx),
            Err(QueryError::DuplicateMutableComponent { .. })
        ));
        assert!(matches!(
            split_sparse_stores_mut::<Pos, Vel>(stores, tag_idx, pos_idx),
            Err(QueryError::WrongStorageKind { .. })
        ));
        assert!(matches!(
            split_sparse_stores_mut::<Pos, Vel>(stores, pos_idx, tag_idx),
            Err(QueryError::WrongStorageKind { .. })
        ));
    }

    #[derive(Clone, Copy)]
    struct Damage(#[allow(dead_code)] u32);

    #[test]
    fn query_effects_send_unregistered_event_aborts() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("insert");
        world
            .begin_run(crate::operation::StageOperation::Update)
            .expect("run");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        assert!(matches!(
            world.visit_mut_batch::<Pos>(pos_idx, false, &[entity], |_, _pos, effects| {
                effects.send(Damage(1))
            }),
            Err(QueryError::WrongQuery { .. })
        ));
        world.end_run();
    }

    fn pos_first_tag_world() -> (World, usize, usize) {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Pos>(ComponentOptions::sparse())
            .expect("pos");
        let tag = builder
            .register_component::<Tag>(ComponentOptions::tag())
            .expect("tag");
        let world = builder.build().expect("build");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let tag_idx = tag.index();
        (world, pos_idx, tag_idx)
    }

    #[test]
    fn visit_two_mut_sparse_sparse_invokes_noop_callback() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos");
        world.insert(entity, Vel(2)).expect("vel");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let vel_idx = world.component_index::<Vel>().expect("vel");
        world
            .visit_two_mut_batch::<Pos, Vel>(
                pos_idx,
                false,
                vel_idx,
                false,
                &[entity],
                noop_visit_two,
            )
            .expect("noop callback");
    }

    #[test]
    fn split_sparse_stores_mut_hits_high_index_wrong_storage_branches() {
        let (mut world, pos_idx, tag_idx) = pos_first_tag_world();
        let stores = &mut world.sparse_stores;
        assert!(matches!(
            split_sparse_stores_mut::<Pos, Vel>(stores, pos_idx, tag_idx),
            Err(QueryError::WrongStorageKind { .. })
        ));
        assert!(matches!(
            split_sparse_stores_mut::<Vel, Pos>(stores, tag_idx, pos_idx),
            Err(QueryError::WrongStorageKind { .. })
        ));
    }

    #[test]
    fn visit_two_mut_mixed_rejects_tag_sparse_storage_on_both_paths() {
        use crate::query::{ExactIdPolicy, QueryPolicy, QueryWindow};

        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Tag>(ComponentOptions::tag())
            .expect("tag");
        builder
            .register_component::<Pos>(ComponentOptions::sparse())
            .expect("pos");
        builder
            .register_component::<TableComp>(ComponentOptions::table())
            .expect("table");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, TableComp(1)).expect("table");
        world.insert(entity, Pos(2)).expect("pos");
        let tag_idx = tag.index();
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let table_idx = world.component_index::<TableComp>().expect("table");

        assert!(matches!(
            world.visit_two_mut_batch::<Tag, TableComp>(
                tag_idx,
                false,
                table_idx,
                true,
                &[entity],
                noop_visit_two
            ),
            Err(QueryError::WrongStorageKind { .. })
        ));

        let later = world.spawn().expect("second table row");
        world.insert(later, TableComp(4)).expect("table");
        let spec = QuerySpec::new().exact_ids(vec![later, entity], ExactIdPolicy::SkipUnavailable);
        let mut ordered = world
            .prepare_query2::<TableComp, Tag>(spec, QueryPolicy::Prepared)
            .expect("ordered table/tag");
        let before = world.change_tick();
        ordered
            .for_each_mut_mut(&mut world, QueryWindow::All, |_, _, _| panic!("empty join"))
            .expect("empty mut/mut");
        ordered
            .for_each_mut_read(&mut world, QueryWindow::All, |_, _, _| panic!("empty join"))
            .expect("empty mut/read");
        assert_eq!(world.change_tick(), before);

        world.add_tag(entity, &tag).expect("tag first row");
        world.add_tag(later, &tag).expect("tag second row");
        assert!(matches!(
            ordered.for_each_mut_mut(&mut world, QueryWindow::All, |_, _, _| panic!(
                "tag has no payload"
            )),
            Err(QueryError::WrongStorageKind { .. })
        ));
        let before = world.change_tick();
        assert!(matches!(
            ordered.for_each_mut_read(&mut world, QueryWindow::All, |_, _, _| panic!("tag has no payload")),
            Err(QueryError::TraversalAborted { entity, detail })
                if entity == later && detail.contains(type_name::<Tag>())
        ));
        assert_eq!(world.change_tick().raw(), before.raw() + 1);

        let sparse_only = world.spawn().expect("sparse only");
        world.insert(sparse_only, Pos(3)).expect("pos");
        assert!(matches!(
            world.visit_two_mut_batch::<TableComp, Pos>(table_idx, true, pos_idx, false, &[sparse_only], noop_visit_two),
            Err(QueryError::TraversalAborted { detail, .. }) if detail.contains("TableComp")
        ));
    }

    use alloc::vec;

    use crate::query::{QueryParams, QuerySpec};

    fn pos_vel_world() -> World {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Pos>(ComponentOptions::sparse())
            .expect("pos");
        builder
            .register_component::<Vel>(ComponentOptions::sparse())
            .expect("vel");
        builder.build().expect("build")
    }

    fn collect_mutated_positions(
        world: &mut World,
        spec: &QuerySpec,
        params: QueryParams<'_>,
    ) -> Vec<i32> {
        let mut values = Vec::new();
        world
            .for_each_mut::<Pos>(spec, params, |_, pos| {
                values.push(pos.0);
                pos.0 += 100;
                Ok(())
            })
            .expect("mutate");
        values
    }

    #[test]
    fn cached_for_each_mut_matches_uncached_without_temporal_filter() {
        let mut world = pos_vel_world();
        let a = world.spawn().expect("a");
        let b = world.spawn().expect("b");
        world.insert(a, Pos(1)).expect("a");
        world.insert(b, Pos(2)).expect("b");

        let spec = QuerySpec::new();
        let cache = world.build_query_cache::<Pos>(spec.clone()).expect("cache");

        let uncached = collect_mutated_positions(&mut world, &spec, QueryParams::new());
        world.insert(a, Pos(1)).expect("reset a");
        world.insert(b, Pos(2)).expect("reset b");
        let cached = collect_mutated_positions(
            &mut world,
            &spec,
            QueryParams::new().membership_cache(&cache),
        );
        assert_eq!(uncached, cached);
        assert_eq!(uncached, vec![1, 2]);
    }

    #[test]
    fn cached_for_each_mut_respects_added_window() {
        let mut world = pos_vel_world();
        let old = world.spawn().expect("old");
        world.insert(old, Pos(1)).expect("old");
        let since_after_old = world.change_tick();

        let new = world.spawn().expect("new");
        world.insert(new, Pos(2)).expect("new");

        let spec = QuerySpec::new().added::<Pos>();
        let cache = world.build_query_cache::<Pos>(spec.clone()).expect("cache");
        let params = QueryParams::new()
            .membership_cache(&cache)
            .since(since_after_old);

        let uncached = collect_mutated_positions(&mut world, &spec, params);
        world.insert(old, Pos(1)).expect("reset old");
        world.insert(new, Pos(2)).expect("reset new");
        let cached = collect_mutated_positions(
            &mut world,
            &spec,
            QueryParams::new()
                .membership_cache(&cache)
                .since(since_after_old),
        );
        assert_eq!(uncached, cached);
        assert_eq!(uncached, vec![2]);
        assert_eq!(
            world.get::<Pos>(old).expect("get").expect("present").0,
            1,
            "older structural member must not be mutated"
        );
    }

    #[test]
    fn cached_for_each_mut_respects_changed_window() {
        let mut world = pos_vel_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("insert");
        let since_before_change = world.change_tick();
        world
            .get_mut::<Pos>(entity)
            .expect("get")
            .expect("present")
            .0 = 9;

        let spec = QuerySpec::new().changed::<Pos>();
        let cache = world.build_query_cache::<Pos>(spec.clone()).expect("cache");
        let params = QueryParams::new()
            .membership_cache(&cache)
            .since(since_before_change);

        let uncached = collect_mutated_positions(&mut world, &spec, params);
        world.insert(entity, Pos(9)).expect("reset");
        let cached = collect_mutated_positions(
            &mut world,
            &spec,
            QueryParams::new()
                .membership_cache(&cache)
                .since(since_before_change),
        );
        assert_eq!(uncached, cached);
        assert_eq!(uncached, vec![9]);
    }

    #[test]
    fn cached_for_each2_mut_respects_added_window() {
        let mut world = pos_vel_world();
        let old = world.spawn().expect("old");
        world.insert(old, Pos(1)).expect("old pos");
        world.insert(old, Vel(10)).expect("old vel");
        let since_after_old = world.change_tick();

        let new = world.spawn().expect("new");
        world.insert(new, Pos(2)).expect("new pos");
        world.insert(new, Vel(20)).expect("new vel");

        let spec = QuerySpec::new().added::<Pos>();
        let cache = world
            .build_query2_cache::<Pos, Vel>(spec.clone())
            .expect("cache");
        let params = QueryParams::new()
            .membership_cache(&cache)
            .since(since_after_old);

        let mut uncached = Vec::new();
        world
            .for_each2_mut::<Pos, Vel>(&spec, params, |_, pos, vel| {
                uncached.push((pos.0, vel.0));
                pos.0 += 1;
                Ok(())
            })
            .expect("uncached");

        world.insert(old, Pos(1)).expect("reset old pos");
        world.insert(new, Pos(2)).expect("reset new pos");

        let mut cached = Vec::new();
        world
            .for_each2_mut::<Pos, Vel>(
                &spec,
                QueryParams::new()
                    .membership_cache(&cache)
                    .since(since_after_old),
                |_, pos, vel| {
                    cached.push((pos.0, vel.0));
                    pos.0 += 1;
                    Ok(())
                },
            )
            .expect("cached");

        assert_eq!(uncached, cached);
        assert_eq!(uncached, vec![(2, 20)]);
        assert_eq!(
            world.get::<Pos>(old).expect("get").expect("present").0,
            1,
            "older structural member must not be mutated"
        );
    }

    #[test]
    fn visit_two_mut_table_table_pair_mutates() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Pos>(ComponentOptions::table())
            .expect("pos");
        builder
            .register_component::<Vel>(ComponentOptions::table())
            .expect("vel");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos");
        world.insert(entity, Vel(2)).expect("vel");
        let pos_idx = world.component_index::<Pos>().expect("pos");
        let vel_idx = world.component_index::<Vel>().expect("vel");
        world
            .visit_two_mut_batch::<Pos, Vel>(
                pos_idx,
                true,
                vel_idx,
                true,
                &[entity],
                |_, pos, vel, _| {
                    pos.0 += vel.0;
                    Ok(())
                },
            )
            .expect("table pair");
        assert_eq!(
            world.get::<Pos>(entity).expect("get").expect("present").0,
            3
        );
    }

    #[test]
    fn adhoc_effect_wrappers_cover_table_q1_uncached_q2_and_duplicate_mutable_error() {
        let mut world = mixed_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos");
        world.insert(entity, TableComp(2)).expect("table");
        world
            .for_each_mut_with_effects::<TableComp>(
                &QuerySpec::new(),
                QueryParams::new(),
                |_, table, _| {
                    table.0 += 1;
                    Ok(())
                },
            )
            .expect("table q1");
        world
            .for_each2_mut_with_effects::<Pos, TableComp>(
                &QuerySpec::new(),
                QueryParams::new(),
                |_, pos, table, _| {
                    pos.0 += table.0;
                    table.0 += 1;
                    Ok(())
                },
            )
            .expect("uncached q2");
        assert_eq!(world.get::<Pos>(entity).expect("get").expect("pos").0, 4);
        assert!(matches!(
            world.for_each2_mut::<Pos, Pos>(&QuerySpec::new(), QueryParams::new(), noop_for_each2,),
            Err(QueryError::DuplicateMutableComponent { .. })
        ));
        world
            .for_each2_mut::<Pos, TableComp>(&QuerySpec::new(), QueryParams::new(), noop_for_each2)
            .expect("execute noop callback");
    }

    #[test]
    fn adhoc_mutation_uses_result_cache_for_q1_and_q2() {
        let mut world = pos_vel_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos");
        world.insert(entity, Vel(2)).expect("vel");
        let spec = QuerySpec::new();
        let q1_result = world
            .build_query_result_cache::<Pos>(spec.clone())
            .expect("q1 result");
        world
            .for_each_mut::<Pos>(
                &spec,
                QueryParams::new().result_cache(&q1_result),
                |_, pos| {
                    pos.0 += 1;
                    Ok(())
                },
            )
            .expect("q1 mutate");
        let q2_result = world
            .build_query2_result_cache::<Pos, Vel>(spec.clone())
            .expect("q2 result");
        world
            .for_each2_mut::<Pos, Vel>(
                &spec,
                QueryParams::new().result_cache(&q2_result),
                |_, pos, vel| {
                    pos.0 += vel.0;
                    Ok(())
                },
            )
            .expect("q2 mutate");
        assert_eq!(world.get::<Pos>(entity).expect("get").expect("pos").0, 4);
    }

    #[test]
    fn prepared_resolved_q2_mut_mut_and_mut_read_execute_and_reject_duplicate_types() {
        use crate::query::{QueryPolicy, QueryWindow};

        let mut world = pos_vel_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos");
        world.insert(entity, Vel(2)).expect("vel");
        let mut mut_mut = world
            .prepare_query2::<Pos, Vel>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("prepare mut mut");
        mut_mut
            .for_each_mut_mut(&mut world, QueryWindow::All, |_, pos, vel| {
                pos.0 += vel.0;
                vel.0 += 1;
                Ok(())
            })
            .expect("mut mut");
        let mut mut_read = world
            .prepare_query2::<Pos, Vel>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("prepare mut read");
        mut_read
            .for_each_mut_read_with_effects(
                &mut world,
                QueryWindow::All,
                noop_for_each2_mut_read_effects,
            )
            .expect("mut read");
        assert_eq!(world.get::<Pos>(entity).expect("get").expect("pos").0, 3);

        let plan = world
            .resolve_query1_plan::<Pos>(&QuerySpec::new())
            .expect("plan");
        let mut scratch = Vec::new();
        let now = world.change_tick();
        assert!(matches!(
            world.for_each2_mut_read_resolved::<Pos, Pos>(
                &plan,
                plan.primary_index,
                plan.primary_is_table,
                None,
                KnownRows::default(),
                &mut scratch,
                ChangeTick::ZERO,
                now,
                noop_for_each2_mut_read_effects,
            ),
            Err(QueryError::DuplicateMutableComponent { .. })
        ));
    }

    #[test]
    fn visit_mut_read_covers_all_storage_pairings() {
        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos");
        world.insert(entity, Vel(2)).expect("vel");
        let pos = world.component_index::<Pos>().expect("pos index");
        let vel = world.component_index::<Vel>().expect("vel index");
        let tick = world.issue_change_tick_query().expect("tick");
        let mut sparse_sparse_visits = 0;
        world
            .visit_mut_read::<Pos, Vel>(pos, false, vel, false, entity, tick, |pos, vel, _| {
                sparse_sparse_visits += 1;
                pos.0 += vel.0;
                Ok(())
            })
            .expect("sparse sparse");
        assert_eq!(sparse_sparse_visits, 1);
        assert_eq!(world.get::<Pos>(entity).expect("get").expect("pos").0, 3);
        assert_eq!(world.get::<Vel>(entity).expect("get").expect("vel").0, 2);

        let mut world = mixed_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(3)).expect("pos");
        world.insert(entity, TableComp(4)).expect("table");
        let pos = world.component_index::<Pos>().expect("pos index");
        let table = world.component_index::<TableComp>().expect("table index");
        let tick = world.issue_change_tick_query().expect("tick");
        let mut sparse_table_visits = 0;
        world
            .visit_mut_read::<Pos, TableComp>(
                pos,
                false,
                table,
                true,
                entity,
                tick,
                |pos, table, _| {
                    sparse_table_visits += 1;
                    pos.0 += table.0;
                    Ok(())
                },
            )
            .expect("sparse table");
        let tick = world.issue_change_tick_query().expect("tick");
        let mut table_sparse_visits = 0;
        world
            .visit_mut_read::<TableComp, Pos>(
                table,
                true,
                pos,
                false,
                entity,
                tick,
                |table, pos, _| {
                    table_sparse_visits += 1;
                    table.0 += pos.0;
                    Ok(())
                },
            )
            .expect("table sparse");
        assert_eq!(sparse_table_visits, 1);
        assert_eq!(table_sparse_visits, 1);
        assert_eq!(world.get::<Pos>(entity).expect("get").expect("pos").0, 7);
        assert_eq!(
            world
                .get::<TableComp>(entity)
                .expect("get")
                .expect("table")
                .0,
            11
        );

        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Pos>(ComponentOptions::table())
            .expect("pos");
        builder
            .register_component::<Vel>(ComponentOptions::table())
            .expect("vel");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(5)).expect("pos");
        world.insert(entity, Vel(6)).expect("vel");
        let pos = world.component_index::<Pos>().expect("pos index");
        let vel = world.component_index::<Vel>().expect("vel index");
        let tick = world.issue_change_tick_query().expect("tick");
        let mut table_table_visits = 0;
        world
            .visit_mut_read::<Pos, Vel>(pos, true, vel, true, entity, tick, |pos, vel, _| {
                table_table_visits += 1;
                pos.0 += vel.0;
                Ok(())
            })
            .expect("table table");
        assert_eq!(table_table_visits, 1);
        assert_eq!(world.get::<Pos>(entity).expect("get").expect("pos").0, 11);
        assert_eq!(world.get::<Vel>(entity).expect("get").expect("vel").0, 6);

        let tick = world.issue_change_tick_query().expect("tick");
        world
            .visit_mut_read::<Pos, Vel>(pos, true, vel, true, entity, tick, noop_visit_mut_read)
            .expect("table table noop callback");
    }

    #[test]
    fn prepared_resolved_q2_propagates_mut_mut_and_mut_read_callback_errors() {
        use crate::query::{QueryPolicy, QueryWindow};

        let mut world = pos_vel_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos");
        world.insert(entity, Vel(2)).expect("vel");

        let mut mut_mut = world
            .prepare_query2::<Pos, Vel>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("prepare mut mut");
        assert!(matches!(
            mut_mut.for_each_mut_mut(&mut world, QueryWindow::All, |entity, _, _| {
                Err(QueryError::TraversalAborted {
                    entity,
                    detail: String::from("mut-mut callback stopped"),
                })
            }),
            Err(QueryError::TraversalAborted { detail, .. })
                if detail == "mut-mut callback stopped"
        ));

        let mut mut_read = world
            .prepare_query2::<Pos, Vel>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("prepare mut read");
        assert!(matches!(
            mut_read.for_each_mut_read(&mut world, QueryWindow::All, |entity, _, _| {
                Err(QueryError::TraversalAborted {
                    entity,
                    detail: String::from("mut-read callback stopped"),
                })
            }),
            Err(QueryError::TraversalAborted { detail, .. })
                if detail == "mut-read callback stopped"
        ));
    }

    #[test]
    fn split_sparse_stores_mut_read_covers_duplicate_and_wrong_type_branches() {
        let mut world = sparse_world();
        let pos = world.component_index::<Pos>().expect("pos");
        assert!(matches!(
            split_sparse_stores_mut_read::<Pos, Pos>(&mut world.sparse_stores, pos, pos),
            Err(QueryError::DuplicateMutableComponent { .. })
        ));

        let (mut world, tag, pos) = pos_and_tag_world();
        assert!(matches!(
            split_sparse_stores_mut_read::<Tag, Pos>(&mut world.sparse_stores, tag, pos),
            Err(QueryError::WrongStorageKind { .. })
        ));
        assert!(matches!(
            split_sparse_stores_mut_read::<Pos, Tag>(&mut world.sparse_stores, pos, tag),
            Err(QueryError::WrongStorageKind { .. })
        ));
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("pos");
        let tick = world.issue_change_tick_query().expect("tick");
        assert!(matches!(
            world.visit_mut_read::<Tag, Pos>(
                tag,
                false,
                pos,
                false,
                entity,
                tick,
                noop_visit_mut_read,
            ),
            Err(QueryError::WrongStorageKind { .. })
        ));

        let mut world = sparse_world();
        let pos = world.component_index::<Pos>().expect("pos");
        let vel = world.component_index::<Vel>().expect("vel");
        split_sparse_stores_mut_read::<Vel, Pos>(&mut world.sparse_stores, vel, pos)
            .expect("reverse-index success");

        let (mut world, pos, tag) = pos_first_tag_world();
        assert!(matches!(
            split_sparse_stores_mut_read::<Pos, Tag>(&mut world.sparse_stores, pos, tag),
            Err(QueryError::WrongStorageKind { .. })
        ));
        assert!(matches!(
            split_sparse_stores_mut_read::<Tag, Pos>(&mut world.sparse_stores, tag, pos),
            Err(QueryError::WrongStorageKind { .. })
        ));
    }

    #[test]
    fn visit_mut_read_reports_missing_components_for_every_storage_pairing() {
        let mut world = sparse_world();
        let pos_only = world.spawn().expect("pos only");
        world.insert(pos_only, Pos(1)).expect("pos");
        let vel_only = world.spawn().expect("vel only");
        world.insert(vel_only, Vel(2)).expect("vel");
        let pos = world.component_index::<Pos>().expect("pos index");
        let vel = world.component_index::<Vel>().expect("vel index");
        let tick = world.issue_change_tick_query().expect("tick");
        assert!(matches!(
            world.visit_mut_read::<Pos, Vel>(
                pos,
                false,
                vel,
                false,
                pos_only,
                tick,
                noop_visit_mut_read,
            ),
            Err(QueryError::TraversalAborted { .. })
        ));
        let tick = world.issue_change_tick_query().expect("tick");
        assert!(matches!(
            world.visit_mut_read::<Pos, Vel>(
                pos,
                false,
                vel,
                false,
                vel_only,
                tick,
                noop_visit_mut_read,
            ),
            Err(QueryError::TraversalAborted { .. })
        ));

        let mut world = mixed_world();
        let sparse_only = world.spawn().expect("sparse only");
        world.insert(sparse_only, Pos(3)).expect("pos");
        let table_only = world.spawn().expect("table only");
        world.insert(table_only, TableComp(4)).expect("table");
        let pos = world.component_index::<Pos>().expect("pos index");
        let table = world.component_index::<TableComp>().expect("table index");
        let tick = world.issue_change_tick_query().expect("tick");
        assert!(matches!(
            world.visit_mut_read::<Pos, TableComp>(
                pos,
                false,
                table,
                true,
                sparse_only,
                tick,
                noop_visit_mut_read,
            ),
            Err(QueryError::TraversalAborted { .. })
        ));
        let tick = world.issue_change_tick_query().expect("tick");
        assert!(matches!(
            world.visit_mut_read::<Pos, TableComp>(
                pos,
                false,
                table,
                true,
                table_only,
                tick,
                noop_visit_mut_read,
            ),
            Err(QueryError::TraversalAborted { .. })
        ));
        let tick = world.issue_change_tick_query().expect("tick");
        assert!(matches!(
            world.visit_mut_read::<TableComp, Pos>(
                table,
                true,
                pos,
                false,
                table_only,
                tick,
                noop_visit_mut_read,
            ),
            Err(QueryError::TraversalAborted { .. })
        ));
        let tick = world.issue_change_tick_query().expect("tick");
        assert!(matches!(
            world.visit_mut_read::<TableComp, Pos>(
                table,
                true,
                pos,
                false,
                sparse_only,
                tick,
                noop_visit_mut_read,
            ),
            Err(QueryError::TraversalAborted { .. })
        ));

        let mut builder = WorldBuilder::new();
        let tag = builder
            .register_component::<Tag>(ComponentOptions::tag())
            .expect("tag");
        builder
            .register_component::<TableComp>(ComponentOptions::table())
            .expect("table");
        let mut wrong_storage = builder.build().expect("world");
        let entity = wrong_storage.spawn().expect("spawn");
        wrong_storage.insert(entity, TableComp(9)).expect("table");
        let table = wrong_storage
            .component_index::<TableComp>()
            .expect("table index");
        let tick = wrong_storage.issue_change_tick_query().expect("tick");
        assert!(matches!(
            wrong_storage.visit_mut_read::<Tag, TableComp>(
                tag.index(),
                false,
                table,
                true,
                entity,
                tick,
                noop_visit_mut_read,
            ),
            Err(QueryError::WrongStorageKind { .. })
        ));

        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Pos>(ComponentOptions::table())
            .expect("pos");
        builder
            .register_component::<Vel>(ComponentOptions::table())
            .expect("vel");
        let mut world = builder.build().expect("world");
        let pos_only = world.spawn().expect("spawn");
        world.insert(pos_only, Pos(5)).expect("pos");
        let pos = world.component_index::<Pos>().expect("pos index");
        let vel = world.component_index::<Vel>().expect("vel index");
        let tick = world.issue_change_tick_query().expect("tick");
        assert!(matches!(
            world.visit_mut_read::<Pos, Vel>(
                pos,
                true,
                vel,
                true,
                pos_only,
                tick,
                noop_visit_mut_read,
            ),
            Err(QueryError::TraversalAborted { .. })
        ));
    }
}
