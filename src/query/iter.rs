//! Typed query iterators backing [`Query1`] and [`Query2`].
//!
//! Iterators walk sparse dense slots, archetype tables, exact id lists, or materialized caches.
//! Change-detection cursors commit on exhaustion, not on partial prefix iteration.
//! A caller can widen a covariant iterator between polls. Cached columns that replace
//! per-row downcasts must still match the exact type at the next poll.

use alloc::rc::Rc;

use crate::entity::EntityId;
use crate::world::query::cached_source::QueryCachedSource;

/// Lazy read iterator over one component type and its resolved query plan.
pub struct Query1<'w, 'c, T: 'static> {
    pub(crate) world: &'w crate::world::World,
    pub(crate) plan: Rc<crate::world::query::plan::ResolvedPlan>,
    pub(crate) params_fingerprint: u64,
    pub(crate) captured_now: crate::time::ChangeTick,
    pub(crate) since: crate::time::ChangeTick,
    pub(crate) cursor_committed: bool,
    pub(crate) cursor: Option<&'c mut crate::query::QueryCursor>,
    pub(crate) additional_covered_required: Option<usize>,
    pub(crate) state: Query1State<'w, T>,
}

/// Active traversal source for a [`Query1`] iterator.
pub(crate) enum Query1State<'w, T: 'static> {
    /// Dense iteration over one sparse component population.
    Sparse {
        store: &'w crate::storage::TypedSparseStorage<T>,
        index: usize,
    },
    /// Row scan across archetypes that contain the driver table component.
    Table {
        archetypes: &'w [usize],
        rows: core::iter::Zip<core::slice::Iter<'w, u32>, core::slice::Iter<'w, T>>,
        row_type: core::any::TypeId,
    },
    /// Caller-ordered exact entity id list.
    Exact { ids: Rc<[EntityId]>, index: usize },
    /// Membership or result cache lookup with optional temporal re-filtering.
    Cached {
        source: QueryCachedSource,
        index: usize,
    },
    /// Prepared-query materialized ids, optionally re-filtered for added/changed windows.
    Borrowed {
        ids: &'w [EntityId],
        index: usize,
        apply_temporal: bool,
        sparse: Option<&'w crate::storage::TypedSparseStorage<T>>,
        bound_type: core::any::TypeId,
    },
    /// Iterator exhausted; cursor may commit on drop.
    Done,
}

/// Lazy read iterator over two component types and their resolved query plan.
pub struct Query2<'w, 'c, A: 'static, B: 'static> {
    pub(crate) world: &'w crate::world::World,
    pub(crate) plan: Rc<crate::world::query::plan::ResolvedPlan>,
    pub(crate) params_fingerprint: u64,
    pub(crate) captured_now: crate::time::ChangeTick,
    pub(crate) since: crate::time::ChangeTick,
    pub(crate) cursor_committed: bool,
    pub(crate) cursor: Option<&'c mut crate::query::QueryCursor>,
    pub(crate) state: Query2State<'w, A, B>,
    pub(crate) second_index: usize,
    pub(crate) second_is_table: bool,
}

/// Active traversal source for a [`Query2`] iterator.
pub(crate) enum Query2State<'w, A: 'static, B: 'static> {
    /// Dense iteration over the smaller sparse driver population.
    Sparse { slots: &'w [u32], index: usize },
    /// Row scan across archetypes that contain the driver table component.
    Table {
        archetypes: &'w [usize],
        rows: core::iter::Enumerate<core::slice::Iter<'w, u32>>,
        first: RunColumn<'w, A>,
        second: RunColumn<'w, B>,
        row_type: core::any::TypeId,
    },
    /// Caller-ordered exact entity id list.
    Exact { ids: Rc<[EntityId]>, index: usize },
    /// Membership or result cache lookup.
    Cached {
        source: QueryCachedSource,
        index: usize,
    },
    /// Prepared-query materialized ids, optionally re-filtered for added/changed windows.
    Borrowed {
        ids: &'w [EntityId],
        index: usize,
        apply_temporal: bool,
    },
    /// Iterator exhausted; cursor may commit on drop.
    Done,
}

/// Columns borrowed only for the current immutable table run.
pub(crate) enum RunColumn<'w, T: 'static> {
    Table(&'w [T]),
    Sparse(&'w crate::storage::TypedSparseStorage<T>),
}

impl<'w, T: 'static> RunColumn<'w, T> {
    fn bind(
        world: &'w crate::world::World,
        archetype: usize,
        index: usize,
        table: bool,
    ) -> Option<Self> {
        if table {
            world.query_table_values(archetype, index).map(Self::Table)
        } else {
            world.sparse_store_by_index(index).ok().map(Self::Sparse)
        }
    }

    fn get(&self, row: usize, entity: EntityId) -> Option<&'w T> {
        match *self {
            Self::Table(values) => values.get(row),
            Self::Sparse(store) => store.get(entity),
        }
    }
}

impl<'w, 'c, T: 'static> Query1<'w, 'c, T> {
    #[allow(clippy::too_many_arguments, dead_code)]
    pub(crate) fn new(
        world: &'w crate::world::World,
        plan: Rc<crate::world::query::plan::ResolvedPlan>,
        since: crate::time::ChangeTick,
        captured_now: crate::time::ChangeTick,
        cursor: Option<&'c mut crate::query::QueryCursor>,
        cached: Option<QueryCachedSource>,
        table_archetypes: Option<&'w [usize]>,
        additional_covered_required: Option<usize>,
    ) -> Result<Self, crate::query::QueryError> {
        let state = world.query1_state::<T>(&plan, cached, table_archetypes)?;
        Ok(Self {
            world,
            params_fingerprint: plan.fingerprint,
            plan,
            captured_now,
            since,
            cursor_committed: false,
            cursor,
            additional_covered_required,
            state,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_prepared(
        world: &'w crate::world::World,
        plan: Rc<crate::world::query::plan::ResolvedPlan>,
        since: crate::time::ChangeTick,
        captured_now: crate::time::ChangeTick,
        cursor: Option<&'c mut crate::query::QueryCursor>,
        materialized: Option<(&'w [EntityId], bool)>,
        table_archetypes: Option<&'w [usize]>,
    ) -> Result<Self, crate::query::QueryError> {
        let state = if let Some((ids, apply_temporal)) = materialized {
            Query1State::Borrowed {
                ids,
                index: 0,
                apply_temporal,
                bound_type: core::any::TypeId::of::<T>(),
                sparse: if plan.primary_is_table || ids.is_empty() {
                    None
                } else {
                    world.typed_sparse_store(plan.primary_index)
                },
            }
        } else {
            world.query1_state::<T>(&plan, None, table_archetypes)?
        };
        // Construct the real source first to preserve storage errors. An empty
        // borrowed source, unlike Done, cannot commit an unpolled cursor on drop.
        let state = if plan.empty_temporal_window(since, captured_now) {
            Query1State::Borrowed {
                ids: &[],
                index: 0,
                apply_temporal: false,
                sparse: None,
                bound_type: core::any::TypeId::of::<T>(),
            }
        } else {
            state
        };
        Ok(Self {
            world,
            params_fingerprint: plan.fingerprint,
            plan,
            captured_now,
            since,
            cursor_committed: false,
            cursor,
            additional_covered_required: None,
            state,
        })
    }

    fn commit_cursor_if_needed(&mut self) {
        if self.cursor_committed {
            return;
        }
        let world = self.world;
        let fingerprint = self.params_fingerprint;
        let cursor = self
            .cursor
            .as_mut()
            .filter(|cursor| cursor.validate(world, fingerprint).is_ok());
        if let Some(cursor) = cursor {
            cursor.commit(self.captured_now);
        }
        self.cursor_committed = true;
    }
}

impl<'w, 'c, T: 'static> Iterator for Query1<'w, 'c, T> {
    type Item = (EntityId, &'w T);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match &mut self.state {
                Query1State::Done => {
                    self.commit_cursor_if_needed();
                    return None;
                }
                Query1State::Sparse { store, index } => {
                    let slots = store.dense_slots();
                    let covered = self
                        .additional_covered_required
                        .unwrap_or(self.plan.primary_index);
                    while *index < slots.len() {
                        let dense_index = *index;
                        let slot = slots[dense_index];
                        *index += 1;
                        let entity = self.world.entity_from_slot(slot);
                        if !self.world.query1_accept_source_covered(
                            entity,
                            &self.plan,
                            self.since,
                            self.captured_now,
                            covered,
                        ) {
                            continue;
                        }
                        let value = store
                            .dense_value(dense_index)
                            .expect("sparse dense slot and value vectors stay aligned");
                        return Some((entity, value));
                    }
                    self.state = Query1State::Done;
                }
                Query1State::Table {
                    archetypes,
                    rows,
                    row_type,
                } => loop {
                    if *row_type != core::any::TypeId::of::<T>() {
                        *rows = [].iter().zip([].iter());
                        *row_type = core::any::TypeId::of::<T>();
                    }
                    for (&slot, value) in rows.by_ref() {
                        let entity = self.world.entity_from_slot(slot);
                        if self.world.query1_accept_source_covered(
                            entity,
                            &self.plan,
                            self.since,
                            self.captured_now,
                            self.additional_covered_required
                                .unwrap_or(self.plan.primary_index),
                        ) {
                            return Some((entity, value));
                        }
                    }
                    let Some((&archetype, rest)) = archetypes.split_first() else {
                        self.state = Query1State::Done;
                        break;
                    };
                    *archetypes = rest;
                    let slots = self.world.archetype_entity_slots(archetype);
                    if !slots.is_empty() {
                        if let Some(values) = self
                            .world
                            .query_table_values(archetype, self.plan.primary_index)
                        {
                            *rows = slots.iter().zip(values);
                        }
                    } else {
                        *archetypes = self.world.skip_empty_table_prefix(rest);
                    }
                },
                Query1State::Exact { ids, index } => {
                    while *index < ids.len() {
                        let entity = ids[*index];
                        *index += 1;
                        if let Some(value) = self.world.query1_match_any_storage::<T>(
                            entity,
                            &self.plan,
                            self.since,
                            self.captured_now,
                        ) {
                            return Some((entity, value));
                        }
                    }
                    self.state = Query1State::Done;
                }
                Query1State::Cached { source, index } => {
                    let ids = match self
                        .world
                        .cached_query_entities(source, self.params_fingerprint)
                    {
                        Ok(ids) => ids,
                        Err(_) => {
                            self.state = Query1State::Done;
                            continue;
                        }
                    };
                    while *index < ids.len() {
                        let entity = ids[*index];
                        *index += 1;
                        let value = if !self.plan.added_indices.is_empty()
                            || !self.plan.changed_indices.is_empty()
                        {
                            self.world.query1_match_any_storage::<T>(
                                entity,
                                &self.plan,
                                self.since,
                                self.captured_now,
                            )
                        } else {
                            self.world.query1_match_cached::<T>(entity, &self.plan)
                        };
                        let value = match value {
                            Some(value) => value,
                            None => continue,
                        };
                        return Some((entity, value));
                    }
                    self.state = Query1State::Done;
                }
                Query1State::Borrowed {
                    ids,
                    index,
                    apply_temporal,
                    sparse,
                    bound_type,
                } => {
                    while *index < ids.len() {
                        let entity = ids[*index];
                        *index += 1;
                        if *apply_temporal
                            && !crate::world::query::filter::entity_matches_temporal(
                                self.world,
                                entity,
                                &self.plan,
                                self.since,
                                self.captured_now,
                            )
                        {
                            continue;
                        }
                        let value = match *sparse {
                            Some(store) if *bound_type == core::any::TypeId::of::<T>() => {
                                store.get(entity)
                            }
                            _ => self.world.query1_match_cached::<T>(entity, &self.plan),
                        };
                        let value = match value {
                            Some(value) => value,
                            None => continue,
                        };
                        return Some((entity, value));
                    }
                    self.state = Query1State::Done;
                }
            }
        }
    }
}

impl<'w, 'c, T: 'static> Drop for Query1<'w, 'c, T> {
    fn drop(&mut self) {
        if matches!(self.state, Query1State::Done) {
            self.commit_cursor_if_needed();
        }
    }
}

impl<'w, 'c, A: 'static, B: 'static> Query2<'w, 'c, A, B> {
    #[allow(clippy::too_many_arguments, dead_code)]
    pub(crate) fn new(
        world: &'w crate::world::World,
        plan: Rc<crate::world::query::plan::ResolvedPlan>,
        since: crate::time::ChangeTick,
        captured_now: crate::time::ChangeTick,
        cursor: Option<&'c mut crate::query::QueryCursor>,
        cached: Option<QueryCachedSource>,
        table_archetypes: Option<&'w [usize]>,
        second_index: usize,
        second_is_table: bool,
    ) -> Result<Self, crate::query::QueryError> {
        let state = Self::state(world, &plan, cached, None, table_archetypes)?;
        Ok(Self {
            world,
            params_fingerprint: plan.fingerprint,
            plan,
            captured_now,
            since,
            cursor_committed: false,
            cursor,
            state,
            second_index,
            second_is_table,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_prepared(
        world: &'w crate::world::World,
        plan: Rc<crate::world::query::plan::ResolvedPlan>,
        since: crate::time::ChangeTick,
        captured_now: crate::time::ChangeTick,
        cursor: Option<&'c mut crate::query::QueryCursor>,
        materialized: Option<(&'w [EntityId], bool)>,
        table_archetypes: Option<&'w [usize]>,
        second_index: usize,
        second_is_table: bool,
    ) -> Result<Self, crate::query::QueryError> {
        let state = Self::state(world, &plan, None, materialized, table_archetypes)?;
        let state = if plan.empty_temporal_window(since, captured_now) {
            Query2State::Borrowed {
                ids: &[],
                index: 0,
                apply_temporal: false,
            }
        } else {
            state
        };
        Ok(Self {
            world,
            params_fingerprint: plan.fingerprint,
            plan,
            captured_now,
            since,
            cursor_committed: false,
            cursor,
            state,
            second_index,
            second_is_table,
        })
    }

    fn state(
        world: &'w crate::world::World,
        plan: &crate::world::query::plan::ResolvedPlan,
        cached: Option<QueryCachedSource>,
        materialized: Option<(&'w [EntityId], bool)>,
        table_archetypes: Option<&'w [usize]>,
    ) -> Result<Query2State<'w, A, B>, crate::query::QueryError> {
        if let Some((ids, apply_temporal)) = materialized {
            return Ok(Query2State::Borrowed {
                ids,
                index: 0,
                apply_temporal,
            });
        }
        if let Some(source) = cached {
            return Ok(Query2State::Cached { source, index: 0 });
        }
        match &plan.traversal {
            crate::world::query::plan::TraversalSource::All => {
                Err(crate::query::QueryError::WrongQuery {
                    detail: alloc::string::String::from(
                        "entity-only plan cannot back a typed query",
                    ),
                })
            }
            crate::world::query::plan::TraversalSource::Sparse { component_index } => {
                let slots = world.sparse_dense_slots(*component_index).ok_or_else(|| {
                    crate::query::QueryError::WrongStorageKind {
                        name: alloc::format!("component {component_index}"),
                    }
                })?;
                Ok(Query2State::Sparse { slots, index: 0 })
            }
            crate::world::query::plan::TraversalSource::Table { .. } => Ok(Query2State::Table {
                archetypes: table_archetypes.expect("table archetypes prepared"),
                rows: [].iter().enumerate(),
                first: RunColumn::Table(&[]),
                second: RunColumn::Table(&[]),
                row_type: core::any::TypeId::of::<(A, B)>(),
            }),
            crate::world::query::plan::TraversalSource::Exact { ids } => Ok(Query2State::Exact {
                ids: ids.ordered().clone(),
                index: 0,
            }),
        }
    }

    fn commit_cursor_if_needed(&mut self) {
        if self.cursor_committed {
            return;
        }
        let world = self.world;
        let fingerprint = self.params_fingerprint;
        let cursor = self
            .cursor
            .as_mut()
            .filter(|cursor| cursor.validate(world, fingerprint).is_ok());
        if let Some(cursor) = cursor {
            cursor.commit(self.captured_now);
        }
        self.cursor_committed = true;
    }

    fn match_entity(&self, entity: EntityId, filter: CandidateFilter) -> Option<(&'w A, &'w B)> {
        let matches = match filter {
            CandidateFilter::Full => crate::world::query::filter::entity_matches_with_covered(
                self.world,
                entity,
                &self.plan,
                self.since,
                self.captured_now,
                &[self.plan.primary_index, self.second_index],
            ),
            CandidateFilter::Temporal => crate::world::query::filter::entity_matches_temporal(
                self.world,
                entity,
                &self.plan,
                self.since,
                self.captured_now,
            ),
            CandidateFilter::Trusted => true,
        };
        if !matches {
            return None;
        }
        let first = self.world.query_component::<A>(
            entity,
            self.plan.primary_index,
            self.plan.primary_is_table,
        )?;
        let second =
            self.world
                .query_component::<B>(entity, self.second_index, self.second_is_table)?;
        Some((first, second))
    }
}

impl<'w, 'c, A: 'static, B: 'static> Iterator for Query2<'w, 'c, A, B> {
    type Item = (EntityId, &'w A, &'w B);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let candidate = match &mut self.state {
                Query2State::Done => {
                    self.commit_cursor_if_needed();
                    return None;
                }
                Query2State::Sparse { slots, index } => {
                    let entity = slots
                        .get(*index)
                        .copied()
                        .map(|slot| self.world.entity_from_slot(slot));
                    *index += usize::from(entity.is_some());
                    entity.map(|entity| (entity, CandidateFilter::Full))
                }
                Query2State::Table {
                    archetypes,
                    rows,
                    first,
                    second,
                    row_type,
                } => loop {
                    if *row_type != core::any::TypeId::of::<(A, B)>() {
                        *rows = [].iter().enumerate();
                        *row_type = core::any::TypeId::of::<(A, B)>();
                    }
                    for (row, &slot) in rows.by_ref() {
                        let entity = self.world.entity_from_slot(slot);
                        if self.world.query1_accept_source_covered(
                            entity,
                            &self.plan,
                            self.since,
                            self.captured_now,
                            self.second_index,
                        ) {
                            if let (Some(a), Some(b)) =
                                (first.get(row, entity), second.get(row, entity))
                            {
                                return Some((entity, a, b));
                            }
                        }
                    }
                    let Some((&archetype, rest)) = archetypes.split_first() else {
                        break None;
                    };
                    *archetypes = rest;
                    let slots = self.world.archetype_entity_slots(archetype);
                    if slots.is_empty() {
                        *archetypes = self.world.skip_empty_table_prefix(rest);
                        continue;
                    }
                    let Some(a) = RunColumn::bind(
                        self.world,
                        archetype,
                        self.plan.primary_index,
                        self.plan.primary_is_table,
                    ) else {
                        continue;
                    };
                    let Some(b) = RunColumn::bind(
                        self.world,
                        archetype,
                        self.second_index,
                        self.second_is_table,
                    ) else {
                        continue;
                    };
                    *first = a;
                    *second = b;
                    *rows = slots.iter().enumerate();
                },
                Query2State::Exact { ids, index } => {
                    let entity = ids.get(*index).copied();
                    *index += usize::from(entity.is_some());
                    entity.map(|entity| (entity, CandidateFilter::Full))
                }
                Query2State::Cached { source, index } => {
                    let ids = match self
                        .world
                        .cached_query_entities(source, self.params_fingerprint)
                    {
                        Ok(ids) => ids,
                        Err(_) => {
                            self.state = Query2State::Done;
                            continue;
                        }
                    };
                    let entity = ids.get(*index).copied();
                    *index += usize::from(entity.is_some());
                    entity.map(|entity| (entity, CandidateFilter::Full))
                }
                Query2State::Borrowed {
                    ids,
                    index,
                    apply_temporal,
                } => {
                    let entity = ids.get(*index).copied();
                    *index += usize::from(entity.is_some());
                    let filter = if *apply_temporal {
                        CandidateFilter::Temporal
                    } else {
                        CandidateFilter::Trusted
                    };
                    entity.map(|entity| (entity, filter))
                }
            };
            let Some((entity, filter)) = candidate else {
                self.state = Query2State::Done;
                continue;
            };
            if let Some((first, second)) = self.match_entity(entity, filter) {
                return Some((entity, first, second));
            }
        }
    }
}

#[derive(Clone, Copy)]
enum CandidateFilter {
    Full,
    Temporal,
    Trusted,
}

impl<'w, 'c, A: 'static, B: 'static> Drop for Query2<'w, 'c, A, B> {
    fn drop(&mut self) {
        if let Query2State::Done = self.state {
            self.commit_cursor_if_needed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::query::{ExactIdPolicy, QueryError, QueryParams, QuerySpec};
    use crate::world::query::plan::{ResolvedPlan, TraversalSource};
    use crate::world::WorldBuilder;
    use alloc::rc::Rc;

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

    #[test]
    fn cached_iterator_stops_when_cache_lookup_fails_mid_iteration() {
        use crate::world::query::cached_source::QueryCachedSource;

        let mut world = sparse_world();
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Pos(1)).expect("insert");
        let plan = world
            .resolve_query1_plan::<Pos>(&QuerySpec::new())
            .expect("plan");
        let cache = world
            .build_query_cache::<Pos>(QuerySpec::new())
            .expect("cache");
        let stale = cache.clone();
        world.invalidate_query_cache(&cache);
        let mut iter = Query1::<Pos> {
            world: &world,
            plan: plan.clone(),
            params_fingerprint: plan.fingerprint,
            captured_now: world.change_tick(),
            since: crate::time::ChangeTick::ZERO,
            cursor_committed: false,
            cursor: None,
            additional_covered_required: None,
            state: Query1State::Cached {
                source: QueryCachedSource::Membership(stale),
                index: 0,
            },
        };
        assert!(iter.next().is_none());
        assert!(matches!(iter.state, Query1State::Done));
    }

    #[test]
    fn query2_new_propagates_query1_resolution_errors() {
        let world = sparse_world();
        let plan = Rc::new(crate::world::query::plan::ResolvedPlan {
            fingerprint: 1,
            primary_index: 0,
            primary_is_table: false,
            traversal: crate::world::query::plan::TraversalSource::Sparse {
                component_index: 99,
            },
            required_indices: alloc::vec![99],
            without_indices: alloc::vec![],
            with_tag_indices: alloc::vec![],
            without_tag_indices: alloc::vec![],
            added_indices: alloc::vec![],
            changed_indices: alloc::vec![],
            exact_id_policy: None,
        });
        assert!(matches!(
            Query2::<Pos, Vel>::new(
                &world,
                plan,
                crate::time::ChangeTick::ZERO,
                crate::time::ChangeTick::ZERO,
                None,
                None,
                None,
                1,
                false,
            ),
            Err(QueryError::WrongStorageKind { .. })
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
        let plan = Rc::new(ResolvedPlan {
            fingerprint: 1,
            primary_index: 0,
            primary_is_table: false,
            traversal: TraversalSource::Sparse { component_index: 0 },
            required_indices: alloc::vec![0],
            without_indices: alloc::vec![],
            with_tag_indices: alloc::vec![],
            without_tag_indices: alloc::vec![],
            added_indices: alloc::vec![],
            changed_indices: alloc::vec![],
            exact_id_policy: None,
        });
        let mut iter = Query2::<Pos, Vel>::new(
            &world,
            plan,
            crate::time::ChangeTick::ZERO,
            world.change_tick(),
            None,
            None,
            None,
            1,
            false,
        )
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
        let plan = world
            .resolve_query1_plan::<Pos>(&QuerySpec::new().without::<Vel>())
            .expect("plan");
        let pos_index = world.component_index::<Pos>().expect("pos index");
        let mut iter: Query1<'_, '_, Pos> = Query1::new(
            &world,
            plan,
            crate::time::ChangeTick::ZERO,
            world.change_tick(),
            None,
            None,
            None,
            Some(pos_index),
        )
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
    fn cached_and_borrowed_query1_return_valid_members() {
        use crate::world::query::cached_source::QueryCachedSource;

        let mut world = sparse_world();
        let entity = world.spawn().expect("entity");
        let stale = world.spawn().expect("stale");
        let missing = world.spawn().expect("missing");
        world.insert(entity, Pos(7)).expect("pos");
        world.insert(stale, Pos(8)).expect("stale pos");
        let spec = QuerySpec::new();
        let plan = world.resolve_query1_plan::<Pos>(&spec).expect("plan");
        let cache = world.build_query_cache::<Pos>(spec).expect("cache");
        world.remove::<Pos>(stale).expect("remove stale pos");
        let mut cached: Query1<'_, '_, Pos> = Query1::new(
            &world,
            plan.clone(),
            crate::time::ChangeTick::ZERO,
            world.change_tick(),
            None,
            Some(QueryCachedSource::Membership(cache)),
            None,
            None,
        )
        .expect("cached");
        assert_eq!(
            cached.next().map(|(id, value)| (id, value.0)),
            Some((entity, 7))
        );
        assert!(cached.next().is_none());
        drop(cached);

        let ids = [missing, entity];
        let mut borrowed: Query1<'_, '_, Pos> = Query1::new_prepared(
            &world,
            plan,
            crate::time::ChangeTick::ZERO,
            world.change_tick(),
            None,
            Some((&ids, false)),
            None,
        )
        .expect("borrowed");
        assert_eq!(
            borrowed.next().map(|(id, value)| (id, value.0)),
            Some((entity, 7))
        );
        assert!(borrowed.next().is_none());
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
    fn query2_rejects_entity_only_plan_and_stale_cache() {
        use crate::world::query::cached_source::QueryCachedSource;

        let mut world = sparse_world();
        let all_plan = Rc::new(ResolvedPlan {
            fingerprint: 9,
            primary_index: 0,
            primary_is_table: false,
            traversal: TraversalSource::All,
            required_indices: alloc::vec![],
            without_indices: alloc::vec![],
            with_tag_indices: alloc::vec![],
            without_tag_indices: alloc::vec![],
            added_indices: alloc::vec![],
            changed_indices: alloc::vec![],
            exact_id_policy: None,
        });
        assert!(matches!(
            Query2::<Pos, Vel>::new(
                &world,
                all_plan,
                crate::time::ChangeTick::ZERO,
                world.change_tick(),
                None,
                None,
                None,
                1,
                false,
            ),
            Err(QueryError::WrongQuery { .. })
        ));

        let entity = world.spawn().expect("entity");
        world.insert(entity, Pos(1)).expect("pos");
        world.insert(entity, Vel(2)).expect("vel");
        let spec = QuerySpec::new();
        let (plan, second_index, second_is_table) =
            world.resolve_query2_plan::<Pos, Vel>(&spec).expect("plan");
        let cache = world.build_query2_cache::<Pos, Vel>(spec).expect("cache");
        {
            let mut cached = Query2::<Pos, Vel>::new(
                &world,
                plan.clone(),
                crate::time::ChangeTick::ZERO,
                world.change_tick(),
                None,
                Some(QueryCachedSource::Membership(cache.clone())),
                None,
                second_index,
                second_is_table,
            )
            .expect("cached iterator");
            assert_eq!(cached.next().map(|(id, _, _)| id), Some(entity));
            assert!(cached.next().is_none());
        }
        let stale = cache.clone();
        world.invalidate_query_cache(&cache);
        let mut iter = Query2::<Pos, Vel>::new(
            &world,
            plan,
            crate::time::ChangeTick::ZERO,
            world.change_tick(),
            None,
            Some(QueryCachedSource::Membership(stale)),
            None,
            second_index,
            second_is_table,
        )
        .expect("iterator");
        assert!(iter.next().is_none());
        assert!(matches!(iter.state, Query2State::Done));
    }

    #[test]
    fn borrowed_query2_selects_temporal_and_trusted_filters() {
        let mut world = sparse_world();
        let matched = world.spawn().expect("matched");
        world.insert(matched, Pos(1)).expect("pos");
        world.insert(matched, Vel(2)).expect("vel");
        let since = world.change_tick();
        world.get_mut::<Pos>(matched).expect("get").expect("pos").0 = 3;
        let spec = QuerySpec::new().changed::<Pos>();
        let (plan, second_index, second_is_table) =
            world.resolve_query2_plan::<Pos, Vel>(&spec).expect("plan");
        let temporal_ids = [matched];
        let mut temporal = Query2::<Pos, Vel>::new_prepared(
            &world,
            plan.clone(),
            since,
            world.change_tick(),
            None,
            Some((&temporal_ids, true)),
            None,
            second_index,
            second_is_table,
        )
        .expect("temporal iterator");
        assert_eq!(temporal.next().map(|(id, _, _)| id), Some(matched));
        assert!(temporal.next().is_none());
        drop(temporal);

        let missing_primary = world.spawn().expect("missing primary");
        world
            .insert(missing_primary, Vel(4))
            .expect("secondary only");
        let trusted_ids = [missing_primary];
        let mut trusted = Query2::<Pos, Vel>::new_prepared(
            &world,
            plan,
            crate::time::ChangeTick::ZERO,
            world.change_tick(),
            None,
            Some((&trusted_ids, false)),
            None,
            second_index,
            second_is_table,
        )
        .expect("trusted iterator");
        assert!(trusted.next().is_none());
    }
}
