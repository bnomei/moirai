//! Resolved query plan types shared by collection, cache, and mutation paths.

use alloc::boxed::Box;
use alloc::collections::BinaryHeap;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::{cell::OnceCell, fmt, ops::Deref};

use crate::entity::EntityId;
use crate::query::ExactIdPolicy;

// Only the exact-ID setter references the sorter. Games using natural traversal
// can leave it out of their linked image without sorting at authoring time.
#[derive(Clone)]
pub(crate) struct ExactInput {
    ordered: Vec<EntityId>,
    build_index: fn(&[EntityId]) -> Box<[usize]>,
}

impl From<Vec<EntityId>> for ExactInput {
    fn from(ordered: Vec<EntityId>) -> Self {
        Self {
            ordered,
            build_index: second_positions,
        }
    }
}

impl Deref for ExactInput {
    type Target = [EntityId];

    fn deref(&self) -> &[EntityId] {
        &self.ordered
    }
}

impl fmt::Debug for ExactInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.ordered.fmt(f)
    }
}

#[derive(Clone)]
pub(crate) struct ExactIds {
    ordered: Rc<[EntityId]>,
    second_positions: OnceCell<Box<[usize]>>,
    build_index: fn(&[EntityId]) -> Box<[usize]>,
}

impl fmt::Debug for ExactIds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.ordered.fmt(f)
    }
}

impl ExactIds {
    pub(crate) fn ordered(&self) -> &Rc<[EntityId]> {
        &self.ordered
    }

    pub(super) fn repeated_ids(&self) -> impl Iterator<Item = EntityId> + '_ {
        // Fingerprint probes also construct a traversal, but only validated plans need this index.
        self.second_positions
            .get_or_init(|| (self.build_index)(&self.ordered))
            .iter()
            .map(move |&i| self.ordered[i])
    }
}

fn second_positions(ids: &[EntityId]) -> Box<[usize]> {
    if ids.windows(2).all(|pair| pair[0] < pair[1]) {
        return Box::default();
    }
    // Repeated handles share a bucket, and few others do, so most lists leave nothing to sort.
    let mut buckets = vec![0u8; (ids.len() * 4).next_power_of_two()];
    let mask = buckets.len() - 1;
    for id in ids {
        let bucket = &mut buckets[id.slot() as usize & mask];
        *bucket = bucket.saturating_add(1);
    }
    let shared = ids
        .iter()
        .copied()
        .zip(0..)
        .filter(|(id, _)| buckets[id.slot() as usize & mask] > 1);
    let shared: BinaryHeap<_> = shared.collect();

    // Equal full handles have the same liveness during a validation pass. Only the
    // second occurrence can be the first live duplicate; later repeats never win.
    let mut seconds = BinaryHeap::new();
    let mut previous = None;
    let mut repeated = false;
    for (id, position) in shared.into_sorted_vec() {
        let repeats = previous == Some(id);
        if repeats && !repeated {
            seconds.push(position);
        }
        repeated = repeats;
        previous = Some(id);
    }
    seconds.into_sorted_vec().into_boxed_slice()
}

/// Private traversal driver chosen during plan resolution.
#[derive(Clone, Debug)]
pub(crate) enum TraversalSource {
    All,
    Sparse { component_index: usize },
    Table { component_index: usize },
    Exact { ids: ExactIds },
}

impl TraversalSource {
    #[cfg(test)]
    pub(crate) fn exact(ids: &[EntityId]) -> Self {
        Self::from_input(&ids.to_vec().into())
    }

    pub(super) fn from_input(input: &ExactInput) -> Self {
        Self::Exact {
            ids: ExactIds {
                ordered: input.ordered.as_slice().into(),
                second_positions: OnceCell::new(),
                build_index: input.build_index,
            },
        }
    }
}

/// Presence (`wanted`) or absence of a component or tag, with storage resolved at plan time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Term {
    pub index: u32,
    pub table: bool,
    pub wanted: bool,
}

/// Normalized structural terms and temporal filter indices with a physical traversal driver.
/// The fingerprint identifies query semantics, so Q2 driver reselection does not invalidate cursors.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedPlan {
    pub fingerprint: u64,
    pub primary_index: usize,
    pub primary_is_table: bool,
    pub traversal: TraversalSource,
    pub terms: Vec<Term>,
    pub added_indices: Vec<usize>,
    pub changed_indices: Vec<usize>,
    pub exact_id_policy: Option<ExactIdPolicy>,
}

impl ResolvedPlan {
    /// Whether rows must also have been added or changed within the caller's window.
    pub(crate) fn windowed(&self) -> bool {
        !(self.added_indices.is_empty() && self.changed_indices.is_empty())
    }
}
