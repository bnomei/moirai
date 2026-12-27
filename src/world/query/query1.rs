//! Typed read-source preparation and structural delta collection.

use core::num::NonZeroU32;

use crate::entity::EntityId;
use crate::query::{
    decode_delta_row, encode_delta_row, KnownRows, Query1, QueryError, QueryParams, QuerySpec,
    Reading,
};
use crate::world::World;

use super::cached_source::QueryCachedSource;
use super::filter::validate_exact_ids;
use super::plan::{ResolvedPlan, TraversalSource};

impl World {
    pub(crate) fn query_fingerprint<T: 'static>(
        &mut self,
        spec: &QuerySpec,
    ) -> Result<u64, QueryError> {
        Ok(self.resolve_query1_plan::<T>(spec)?.fingerprint)
    }

    #[allow(dead_code)]
    pub(crate) fn query<'w, 'c, T: 'static>(
        &'w mut self,
        spec: &QuerySpec,
        params: QueryParams<'c>,
    ) -> Result<Query1<'w, 'c, T>, QueryError> {
        let plan = self.resolve_query1_plan::<T>(spec)?;
        Query1::new(self.read_query(&plan, params)?)
    }

    /// Validates a one-off read and captures its change window before borrowing its sources.
    /// `plan` must be present in this world's general or exact-id plan cache.
    /// Refreshed cache ids replace storage traversal; table archetypes are prepared only
    /// for an uncached table driver.
    pub(crate) fn read_query<'w, 'c>(
        &'w mut self,
        plan: &ResolvedPlan,
        params: QueryParams<'c>,
    ) -> Result<Reading<'w, 'c>, QueryError> {
        validate_exact_ids(self, plan)?;
        self.validate_query_params_caches(&params, plan)?;
        let captured_now = self.change_tick();
        let since = params.since_tick(plan.fingerprint, self)?;

        let cached = if let Some(cache) = params.result_cache {
            self.refresh_result_cache(cache, plan, since, captured_now)?;
            Some(QueryCachedSource::Result(cache.clone()))
        } else if let Some(cache) = params.membership_cache {
            self.refresh_membership_cache(cache, plan)?;
            Some(QueryCachedSource::Membership(cache.clone()))
        } else {
            None
        };
        let table_component = match plan.traversal {
            TraversalSource::Table { component_index } if cached.is_none() => Some(component_index),
            _ => None,
        };
        if let Some(component_index) = table_component {
            self.ensure_table_archetypes(component_index);
        }

        let world = &*self;
        let listed = match &cached {
            Some(source) => Some(world.cached_query_entities(source, plan.fingerprint)?),
            None => None,
        };
        let plan = world
            .cached_plan(plan.fingerprint)
            .expect("plan was just resolved");
        let window = (since, captured_now);
        let known = KnownRows::default();
        Ok(Reading::new(
            world,
            plan,
            window,
            params.cursor,
            listed,
            known,
        ))
    }

    #[inline]
    pub(crate) fn row_entity(&self, slot: u32) -> EntityId {
        self.allocator.row_entity(slot)
    }

    #[inline]
    pub(crate) fn table_location(&self, slot: u32) -> Option<(u32, usize)> {
        self.archetypes.locate(slot)
    }

    pub(crate) fn query_table_values<T: 'static>(
        &self,
        archetype: usize,
        index: usize,
    ) -> Option<&[T]> {
        self.archetypes.table_values(archetype, index as u32)
    }

    #[cfg(test)]
    pub(crate) fn entity_from_slot(&self, slot: u32) -> EntityId {
        let generation = self.allocator.generation_for_slot(slot as usize);
        EntityId::from_owned_parts(self.owner_token().token(), slot, generation)
    }

    /// Rows of one driver archetype, or none when it fails a table term of `plan`.
    pub(crate) fn query_run(&self, archetype: usize, plan: &ResolvedPlan) -> &[u32] {
        self.archetypes.run(archetype, &plan.terms)
    }

    pub(crate) fn skip_empty_table_prefix<'a>(&self, rest: &'a [usize]) -> &'a [usize] {
        self.archetypes.skip_empty_prefix(rest)
    }

    pub(crate) fn table_archetypes(&self, component_index: usize) -> Option<&[usize]> {
        self.table_archetype_cache
            .get(component_index)
            .map(|(_, list)| &list[..])
    }

    pub(crate) fn query_topology_revision(&self) -> u64 {
        self.query_topology_revision
    }

    pub(crate) fn register_query_delta_cursor(&mut self) -> alloc::rc::Rc<core::cell::Cell<u64>> {
        let cursor = alloc::rc::Rc::new(core::cell::Cell::new(self.query_delta_next_sequence));
        self.query_delta_cursors
            .push(alloc::rc::Rc::downgrade(&cursor));
        cursor
    }

    /// A lone remaining log record is returned directly when relevant; larger batches are
    /// deduplicated into `entities`. Only buffered rows have reverse entries to clear next time.
    pub(crate) fn collect_query_delta_entities(
        &self,
        cursor: &core::cell::Cell<u64>,
        plan: &ResolvedPlan,
        entities: &mut alloc::vec::Vec<EntityId>,
        reverse: &mut alloc::vec::Vec<Option<NonZeroU32>>,
    ) -> Option<EntityId> {
        for entity in entities.drain(..) {
            reverse[entity.slot() as usize] = None;
        }

        let offset = self.query_delta_offset(cursor.get());
        if self.query_delta_changes.len() - offset == 1 {
            let change = self.query_delta_changes[offset];
            cursor.set(self.query_delta_next_sequence);
            return plan_depends_on_component(plan, change.component_index as usize)
                .then(|| change.entity(&self.owner));
        }
        for &change in self.query_delta_changes.range(offset..) {
            if !plan_depends_on_component(plan, change.component_index as usize) {
                continue;
            }

            let entity = change.entity(&self.owner);
            let slot = change.slot as usize;
            if reverse.len() <= slot {
                reverse.resize(slot + 1, None);
            }
            if let Some(row) = reverse[slot] {
                // Slot reuse can put multiple generations in the retained log.
                // Only the most recent generation can determine final membership.
                entities[decode_delta_row(row)] = entity;
            } else {
                reverse[slot] = Some(encode_delta_row(entities.len()));
                entities.push(entity);
            }
        }
        cursor.set(self.query_delta_next_sequence);
        None
    }

    pub(crate) fn query_component_population(
        &self,
        component_index: usize,
        is_table: bool,
    ) -> usize {
        if is_table {
            self.archetypes.component_population(component_index as u32)
        } else {
            self.sparse_dense_slots(component_index)
                .map_or(0, <[u32]>::len)
        }
    }

    pub(crate) fn query_component_topology_revision(&self, component_index: usize) -> u64 {
        self.query_component_revisions[component_index]
    }

    #[cfg(test)]
    pub(crate) fn query_delta_log_len_for_test(&self) -> usize {
        self.query_delta_changes.len()
    }

    #[cfg(test)]
    pub(crate) fn seed_query_delta_exhaustion_for_test(
        &mut self,
        cursor: &core::cell::Cell<u64>,
        entity: EntityId,
        component_index: usize,
    ) {
        cursor.set(u64::MAX - 1);
        self.push_query_delta_change(entity, component_index);
        self.query_delta_next_sequence = u64::MAX;
    }

    #[cfg(test)]
    pub(crate) fn query_delta_sequences_for_test(&self) -> alloc::vec::Vec<u64> {
        (self.query_delta_retained_start()..self.query_delta_next_sequence).collect()
    }
}

fn plan_depends_on_component(plan: &ResolvedPlan, component_index: usize) -> bool {
    plan.terms
        .iter()
        .any(|term| term.index as usize == component_index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::query::{ExactIdPolicy, QueryParams, QuerySpec};
    use crate::world::WorldBuilder;

    #[derive(Clone, Copy)]
    struct Sparse(i32);

    #[derive(Clone, Copy)]
    struct Table(i32);

    fn world() -> World {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Sparse>(ComponentOptions::sparse())
            .expect("sparse");
        builder
            .register_component::<Table>(ComponentOptions::table())
            .expect("table");
        builder.build().expect("world")
    }

    #[test]
    fn delta_removal_keeps_its_generation_after_unrelated_slot_reuse() {
        let mut world = world();
        let old = world.spawn().unwrap();
        world.insert(old, Sparse(1)).unwrap();
        let plan = world
            .resolve_query1_plan::<Sparse>(&QuerySpec::new())
            .unwrap();
        let fast = world.register_query_delta_cursor();
        let slow = world.register_query_delta_cursor();
        world.despawn(old).unwrap();
        let new = world.spawn().unwrap();
        assert_eq!(new.slot(), old.slot());
        assert_ne!(new, old);

        let mut changed = alloc::vec::Vec::new();
        let mut reverse = alloc::vec::Vec::new();
        assert_eq!(
            world.collect_query_delta_entities(&fast, &plan, &mut changed, &mut reverse),
            Some(old)
        );
        world.insert(new, Table(2)).unwrap();
        assert_eq!(
            world.collect_query_delta_entities(&slow, &plan, &mut changed, &mut reverse),
            None
        );
        assert_eq!(changed.as_slice(), &[old]);
    }

    #[test]
    fn internal_query1_executes_sparse_table_exact_and_cache_sources() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Sparse(3)).expect("sparse");
        world.insert(entity, Table(4)).expect("table");

        assert_eq!(
            world
                .query::<Sparse>(&QuerySpec::new(), QueryParams::new())
                .expect("sparse query")
                .map(|(_, value)| value.0)
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![3]
        );
        assert_eq!(
            world
                .query::<Table>(&QuerySpec::new(), QueryParams::new())
                .expect("table query")
                .map(|(_, value)| value.0)
                .collect::<alloc::vec::Vec<_>>(),
            alloc::vec![4]
        );

        let exact =
            QuerySpec::new().exact_ids(alloc::vec![entity], ExactIdPolicy::ErrorOnUnavailable);
        assert_eq!(
            world
                .query::<Sparse>(&exact, QueryParams::new())
                .expect("exact query")
                .count(),
            1
        );

        let spec = QuerySpec::new();
        let membership = world
            .build_query_cache::<Sparse>(spec.clone())
            .expect("membership");
        let result = world
            .build_query_result_cache::<Sparse>(spec.clone())
            .expect("result");
        assert_eq!(
            world
                .query::<Sparse>(&spec, QueryParams::new().membership_cache(&membership))
                .expect("membership query")
                .count(),
            1
        );
        assert_eq!(
            world
                .query::<Sparse>(&spec, QueryParams::new().result_cache(&result))
                .expect("result query")
                .count(),
            1
        );
    }

    #[test]
    fn query1_requires_a_component_of_the_other_storage_kind() {
        let mut world = world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Sparse(5)).expect("sparse");
        world.insert(entity, Table(6)).expect("table");
        let sparse_only = world.spawn().expect("sparse only");
        world.insert(sparse_only, Sparse(7)).expect("sparse");

        assert!(world
            .query::<Sparse>(&QuerySpec::new().with::<Table>(), QueryParams::new())
            .expect("sparse driver with table requirement")
            .map(|(entity, value)| (entity, value.0))
            .eq([(entity, 5)]));
        assert!(world
            .query::<Table>(&QuerySpec::new().with::<Sparse>(), QueryParams::new())
            .expect("table driver with sparse requirement")
            .map(|(id, value)| (id, value.0))
            .eq([(entity, 6)]));
    }
}
