//! Cached resolution of [`QuerySpec`](crate::query::QuerySpec) into [`ResolvedPlan`].

use alloc::rc::Rc;
use alloc::vec::Vec;

use crate::query::{QueryError, QuerySpec};
use crate::world::World;

use super::plan::{ResolvedPlan, TraversalSource};
use super::spec::{prepare_query1, prepare_query2, resolve_entities};

/// Specs come from code and are few, but a list of exact ids may never come back. The cache keeps
/// only this many plans with such lists.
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
        let mut scratch = self.query_resolve_scratch.borrow_mut();
        let prepared = prepare_query1::<T>(self, spec, &mut scratch)?;
        if let Some(plan) = self.cached_plan(prepared.fingerprint) {
            return Ok(Rc::clone(plan));
        }
        let plan = prepared.into_plan(&self.registry, None);
        drop(scratch);
        Ok(self.cache_plan(plan))
    }

    pub(crate) fn resolve_query2_plan<A: 'static, B: 'static>(
        &mut self,
        spec: &QuerySpec,
    ) -> Result<(Rc<ResolvedPlan>, usize, bool), QueryError> {
        let mut scratch = self.query_resolve_scratch.borrow_mut();
        let (prepared, second_index, second_is_table) =
            prepare_query2::<A, B>(self, spec, &mut scratch)?;
        let fingerprint = prepared.fingerprint;
        if let Some(plan) = self.cached_plan(fingerprint) {
            return Ok((Rc::clone(plan), second_index, second_is_table));
        }
        let second = Some((&*self, second_index, second_is_table));
        let plan = prepared.into_plan(&self.registry, second);
        drop(scratch);
        Ok((self.cache_plan(plan), second_index, second_is_table))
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
}
