//! Cached resolution of [`QuerySpec`](crate::query::QuerySpec) into [`ResolvedPlan`].

use alloc::rc::Rc;
use alloc::vec::Vec;

use crate::query::{QueryError, QuerySpec};
use crate::world::World;

use super::plan::{ResolvedPlan, TraversalSource};
use super::spec::{prepare_query, resolve_entities, ComponentType, SecondComponent};

/// Bounds cached exact-id plans so distinct caller-supplied lists cannot accumulate indefinitely.
const EXACT_PLANS_KEPT: usize = 8;

/// Reusable buffers for query spec index resolution.
#[derive(Default)]
pub(crate) struct QueryResolveScratch {
    pub required: Vec<usize>,
    pub without: Vec<usize>,
    pub with_tags: Vec<usize>,
    pub without_tags: Vec<usize>,
}

impl World {
    pub(crate) fn resolve_entity_plan(
        &mut self,
        spec: &QuerySpec,
    ) -> Result<Rc<ResolvedPlan>, QueryError> {
        let fingerprint = {
            let mut scratch = self.query_resolve_scratch.borrow_mut();
            super::spec::peek_entities_fingerprint(self, spec, &mut scratch)?
        };
        if let Some(plan) = self.cached_plan(fingerprint) {
            return Ok(plan.clone());
        }
        let plan = {
            let mut scratch = self.query_resolve_scratch.borrow_mut();
            resolve_entities(self, spec, &mut scratch)?
        };
        Ok(self.cache_plan(plan))
    }

    pub(super) fn cached_plan(&self, fingerprint: u64) -> Option<&Rc<ResolvedPlan>> {
        let same = |plan: &&Rc<ResolvedPlan>| plan.fingerprint == fingerprint;
        let cached = self.resolved_plan_cache.get(&fingerprint);
        cached.or_else(|| self.exact_plans.iter().find(same))
    }

    fn cache_plan(&mut self, plan: ResolvedPlan) -> Rc<ResolvedPlan> {
        let plan = Rc::new(plan);
        if matches!(plan.traversal, TraversalSource::Exact { .. }) {
            if self.exact_plans.len() == EXACT_PLANS_KEPT {
                self.exact_plans.pop_front();
            }
            self.exact_plans.push_back(Rc::clone(&plan));
        } else {
            self.resolved_plan_cache
                .insert(plan.fingerprint, Rc::clone(&plan));
        }
        plan
    }

    pub(crate) fn resolve_query1_plan<T: 'static>(
        &mut self,
        spec: &QuerySpec,
    ) -> Result<Rc<ResolvedPlan>, QueryError> {
        let (plan, _) = self.resolve_plan(spec, ComponentType::of::<T>(), None)?;
        Ok(plan)
    }

    pub(crate) fn resolve_query2_plan<A: 'static, B: 'static>(
        &mut self,
        spec: &QuerySpec,
    ) -> Result<(Rc<ResolvedPlan>, usize, bool), QueryError> {
        let second = Some(ComponentType::of::<B>());
        let (plan, second) = self.resolve_plan(spec, ComponentType::of::<A>(), second)?;
        let (index, is_table) = second.expect("a second component was resolved");
        Ok((plan, index, is_table))
    }

    /// Resolves and caches a typed query plan from runtime component identities.
    #[inline(never)]
    pub(crate) fn resolve_plan(
        &mut self,
        spec: &QuerySpec,
        first: ComponentType,
        second: Option<ComponentType>,
    ) -> Result<(Rc<ResolvedPlan>, SecondComponent), QueryError> {
        let mut scratch = self.query_resolve_scratch.borrow_mut();
        let (prepared, second) = prepare_query(self, spec, &mut scratch, first, second)?;
        if let Some(plan) = self.cached_plan(prepared.fingerprint) {
            return Ok((Rc::clone(plan), second));
        }
        let driver = second.map(|(index, is_table)| (&*self, index, is_table));
        let plan = prepared.into_plan(&self.registry, driver);
        drop(scratch);
        Ok((self.cache_plan(plan), second))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::entity::EntityId;
    use crate::query::{ExactIdPolicy, QueryCursor, QueryPolicy, QueryWindow};
    use crate::world::WorldBuilder;

    #[derive(Clone, Copy)]
    struct Value;

    #[test]
    fn changing_id_lists_do_not_pile_up_and_dropped_ones_still_work() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Value>(ComponentOptions::sparse())
            .unwrap();
        let mut world = builder.build().unwrap();
        let ids: Vec<EntityId> = (0..100).map(|_| world.spawn().unwrap()).collect();
        for &id in &ids {
            world.insert(id, Value).unwrap();
        }
        let spec = |at: usize| {
            QuerySpec::new().exact_ids(alloc::vec![ids[at]], ExactIdPolicy::ErrorOnUnavailable)
        };
        let mut any = world
            .prepare_query1::<Value>(QuerySpec::new(), QueryPolicy::Prepared)
            .unwrap();
        let mut first = world
            .prepare_query1::<Value>(spec(0), QueryPolicy::Prepared)
            .unwrap();
        let mut cursor = QueryCursor::from_spec_start::<Value>(&mut world, &spec(0)).unwrap();
        for (at, &id) in ids.iter().enumerate().skip(1) {
            let mut query = world
                .prepare_query1::<Value>(spec(at), QueryPolicy::Prepared)
                .unwrap();
            let found = query.iter(&mut world, QueryWindow::All).unwrap();
            assert!(found.map(|(id, _)| id).eq([id]));
        }
        assert_eq!(world.exact_plans.len(), EXACT_PLANS_KEPT);
        assert_eq!(world.resolved_plan_cache.len(), 1);

        // The first list has left the cache, but its handle and cursor remain valid.
        let window = QueryWindow::Cursor(&mut cursor);
        let found = first.iter(&mut world, window).unwrap();
        assert!(found.map(|(id, _)| id).eq([ids[0]]));
        let found = any.iter(&mut world, QueryWindow::All).unwrap();
        assert_eq!(found.count(), ids.len());
    }

    #[test]
    fn a_plan_found_by_a_colliding_hash_cannot_reach_another_type() {
        for options in [ComponentOptions::sparse(), ComponentOptions::table()] {
            let mut builder = WorldBuilder::new();
            builder.register_component::<u8>(options).unwrap();
            builder.register_component::<[u64; 8]>(options).unwrap();
            let mut world = builder.build().unwrap();
            let id = world.spawn().unwrap();
            world.insert(id, 1u8).unwrap();
            world.insert(id, [2u64; 8]).unwrap();

            // Plans are cached by a 64-bit hash alone. Let the wide type find the byte's plan.
            let spec = QuerySpec::new();
            let byte = world.resolve_query1_plan::<u8>(&spec).unwrap();
            let wide = world.resolve_query1_plan::<[u64; 8]>(&spec).unwrap();
            world.resolved_plan_cache.insert(wide.fingerprint, byte);
            let mut query = world
                .prepare_query1::<[u64; 8]>(spec, QueryPolicy::Prepared)
                .unwrap();
            let read = query.iter(&mut world, QueryWindow::All);
            assert_eq!(read.map_or(0, Iterator::count), 0);
            assert!(query
                .for_each_mut(&mut world, QueryWindow::All, |_, _| Ok(()))
                .is_err());
            assert_eq!(world.get::<u8>(id), Ok(Some(&1)));
        }
    }
}
