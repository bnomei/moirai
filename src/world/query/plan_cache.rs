//! Cached resolution of [`QuerySpec`](crate::query::QuerySpec) into [`ResolvedPlan`].

use alloc::rc::Rc;
use alloc::vec::Vec;

use crate::query::{QueryError, QuerySpec};
use crate::world::World;

use super::plan::ResolvedPlan;
use super::spec::{prepare_query1, prepare_query2, resolve_entities};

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
        if let Some(plan) = self.resolved_plan_cache.get(&fingerprint) {
            return Ok(plan.clone());
        }
        let plan = {
            let mut scratch = self.query_resolve_scratch.borrow_mut();
            Rc::new(resolve_entities(self, spec, &mut scratch)?)
        };
        self.resolved_plan_cache.insert(fingerprint, plan.clone());
        Ok(plan)
    }

    pub(crate) fn resolve_query1_plan<T: 'static>(
        &mut self,
        spec: &QuerySpec,
    ) -> Result<Rc<ResolvedPlan>, QueryError> {
        let mut scratch = self.query_resolve_scratch.borrow_mut();
        let prepared = prepare_query1::<T>(self, spec, &mut scratch)?;
        Ok(Rc::clone(
            self.resolved_plan_cache
                .entry(prepared.fingerprint)
                .or_insert_with(|| Rc::new(prepared.into_plan(&self.registry, None))),
        ))
    }

    pub(crate) fn resolve_query2_plan<A: 'static, B: 'static>(
        &mut self,
        spec: &QuerySpec,
    ) -> Result<(Rc<ResolvedPlan>, usize, bool), QueryError> {
        let mut scratch = self.query_resolve_scratch.borrow_mut();
        let (prepared, second_index, second_is_table) =
            prepare_query2::<A, B>(self, spec, &mut scratch)?;
        let fingerprint = prepared.fingerprint;
        if let Some(plan) = self.resolved_plan_cache.get(&fingerprint) {
            return Ok((Rc::clone(plan), second_index, second_is_table));
        }
        // Population reads borrow the world, so do not hold a mutable map entry here.
        let plan = Rc::new(
            prepared.into_plan(&self.registry, Some((self, second_index, second_is_table))),
        );
        self.resolved_plan_cache
            .insert(fingerprint, Rc::clone(&plan));
        Ok((plan, second_index, second_is_table))
    }
}
