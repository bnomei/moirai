//! Schedule execution lease attachment and world runtime introspection.
//!
//! An active [`ExecutionLease`](crate::schedule::ExecutionLease) locks declared resources.
//! Runtime probes expose guard, mutation-poison, fixed-step, and condition state.

use alloc::rc::Weak;
use alloc::vec::Vec;
use core::any::TypeId;

use crate::schedule::ExecutionLease;
use crate::state::State;
use crate::time::ChangeTick;

impl super::World {
    pub(crate) fn attach_execution_lease_with_locks(
        &mut self,
        lease: Weak<()>,
        locked_resources: Vec<TypeId>,
    ) {
        self.resources.install_lease_locks(locked_resources);
        self.execution_lease = Some(lease);
    }

    pub(crate) fn prune_dead_execution_lease(&mut self) {
        if let Some(weak) = &self.execution_lease {
            if !ExecutionLease::is_weak_alive(weak) {
                self.resources.release_lease_locks();
                self.execution_lease = None;
            }
        }
    }

    pub(crate) fn has_live_execution_lease(&self) -> bool {
        self.execution_lease
            .as_ref()
            .is_some_and(ExecutionLease::is_weak_alive)
    }

    pub(crate) fn validate_execution_lease(&self, lease: &ExecutionLease) -> bool {
        self.execution_lease
            .as_ref()
            .is_some_and(|weak| ExecutionLease::same_weak(weak, lease))
    }

    /// Whether no schedule stage is currently executing against this world.
    pub fn run_guard_is_idle(&self) -> bool {
        self.run_guard.is_idle()
    }

    /// Whether change-tick exhaustion has poisoned further world mutation.
    pub fn is_mutation_poisoned(&self) -> bool {
        self.mutation_poisoned
    }

    pub(crate) fn resource_present(&self, type_id: TypeId) -> bool {
        self.resources.contains_type(type_id)
    }

    pub(crate) fn resource_slot(&self, type_id: TypeId) -> Option<usize> {
        self.resources.index_of(type_id)
    }

    pub(crate) fn resource_ticks_at(&self, slot: usize) -> Option<(ChangeTick, ChangeTick)> {
        self.resources.ticks_at(slot)
    }

    pub(crate) fn resource_type_name(&self, type_id: TypeId) -> Option<&str> {
        self.resources.type_name(type_id)
    }

    pub(crate) fn issue_change_tick_for_state(
        &mut self,
    ) -> Result<ChangeTick, crate::world::WorldError> {
        self.issue_change_tick()
    }

    pub(crate) fn set_fixed_step(&mut self, step: Option<crate::time::FixedStep>) {
        self.fixed_step = step;
    }

    /// Fixed-update step metadata installed for the current schedule pass.
    pub fn fixed_step(&self) -> Option<crate::time::FixedStep> {
        self.fixed_step
    }

    /// Reads condition state at a slot resolved for `State<S>` in this world's registry.
    /// Vacant or temporarily scoped-out entries are treated as absent.
    pub(crate) fn probe_state_at<S: Eq + 'static>(&self, slot: usize) -> Option<&State<S>> {
        self.resources.get_optional_at::<State<S>>(slot)
    }
}
