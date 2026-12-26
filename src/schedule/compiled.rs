//! Compiled schedule layout produced by [`crate::schedule::builder::ScheduleBuilder`].
//!
//! Holds deterministic per-stage system order, runtime enable flags, set gates,
//! and the execution lease token mirrored weakly on the world.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use crate::operation::StageOperation;
use crate::schedule::condition::Condition;
use crate::schedule::owner::{ExecutionLease, ScheduleOwner};
use crate::schedule::stage::StageDescriptor;
use crate::schedule::system::{FlushMode, SystemBody, SystemId};
use crate::time::{FixedAccumulator, FixedConfig};

/// One stage's descriptor plus topologically sorted system indices.
pub(crate) struct CompiledStage {
    pub descriptor: StageDescriptor,
    pub system_order: Vec<usize>,
    /// Bounds the sets of all member systems, including currently disabled ones.
    pub set_range: core::ops::Range<usize>,
}

/// Runnable system body with conditions, flush policy, and compiled event access.
pub(crate) struct CompiledSystem {
    pub name: String,
    pub body: SystemBody,
    pub enabled: bool,
    pub flush_mode: FlushMode,
    pub conditions: Box<[Condition]>,
    pub in_set_index: Option<usize>,
    pub id: SystemId,
    pub event_access: Rc<crate::world::guard::EventAccess>,
}

/// Frozen schedule graph and per-operation stage indices used by the runner.
pub(crate) struct CompiledSchedule {
    pub owner: ScheduleOwner,
    pub lease: ExecutionLease,
    pub generation: u32,
    pub stages: Vec<CompiledStage>,
    pub systems: Vec<CompiledSystem>,
    pub update_stage_order: Vec<usize>,
    pub render_stage_order: Vec<usize>,
    pub startup_stage: Option<usize>,
    pub fixed_stage: Option<usize>,
    pub fixed_config: Option<FixedConfig>,
    pub fixed_accumulator: FixedAccumulator,
    pub startup_complete: bool,
    pub set_conditions: Vec<Condition>,
    /// Bounds set conditions with temporal cursors; empty when none need advancing.
    pub cursor_range: core::ops::Range<usize>,
}

impl CompiledSchedule {
    /// Stage indices for an operation in compiled registration order.
    pub fn operation_stages(&self, operation: StageOperation) -> &[usize] {
        match operation {
            StageOperation::Update => &self.update_stage_order,
            StageOperation::Render => &self.render_stage_order,
        }
    }

    /// Whether this is the Startup stage after its one successful run.
    pub fn is_finished_startup(&self, stage_index: usize) -> bool {
        self.startup_complete && self.startup_stage == Some(stage_index)
    }

    pub fn stage_operation(&self, stage_index: usize) -> StageOperation {
        self.stages[stage_index].descriptor.operation
    }

    pub fn stage_flush_mode(&self, stage_index: usize) -> FlushMode {
        self.stages[stage_index].descriptor.flush_mode
    }

    #[allow(dead_code)]
    pub fn system_name(&self, system_index: usize) -> &str {
        &self.systems[system_index].name
    }

    /// Toggles runtime execution without recompiling the schedule graph.
    pub fn set_system_enabled(
        &mut self,
        id: &SystemId,
        enabled: bool,
    ) -> Result<(), crate::schedule::ScheduleError> {
        id.validate_owner(&self.owner, self.generation)?;
        let system = self
            .systems
            .get_mut(id.index())
            .ok_or(crate::schedule::ScheduleError::StaleHandle)?;
        system.enabled = enabled;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::stage;
    use alloc::boxed::Box;
    use alloc::vec;

    fn compiled_with_update_stage() -> CompiledSchedule {
        CompiledSchedule {
            owner: ScheduleOwner::new(),
            lease: ExecutionLease::new(),
            generation: 1,
            stages: vec![CompiledStage {
                descriptor: StageDescriptor {
                    label: String::from(stage::UPDATE),
                    operation: StageOperation::Update,
                    flush_mode: FlushMode::Final,
                },
                system_order: Vec::new(),
                set_range: 0..0,
            }],
            systems: Vec::new(),
            update_stage_order: vec![0],
            render_stage_order: Vec::new(),
            startup_stage: None,
            fixed_stage: None,
            fixed_config: None,
            fixed_accumulator: FixedAccumulator::new(),
            startup_complete: false,
            set_conditions: Vec::new(),
            cursor_range: 0..0,
        }
    }

    #[test]
    fn system_name_returns_registered_label() {
        let mut schedule = compiled_with_update_stage();
        schedule.systems.push(CompiledSystem {
            name: String::from("work"),
            body: Box::new(|_world, _dt| Ok(())),
            enabled: true,
            flush_mode: FlushMode::Final,
            in_set_index: None,
            conditions: Box::default(),
            id: SystemId::new(schedule.owner.clone(), 0, schedule.generation),
            event_access: Rc::new(crate::world::guard::EventAccess::default()),
        });
        assert_eq!(schedule.system_name(0), "work");
    }

    #[test]
    fn operation_stages_returns_update_order() {
        let compiled = compiled_with_update_stage();
        assert_eq!(compiled.operation_stages(StageOperation::Update), &[0]);
    }

    #[test]
    fn set_system_enabled_rejects_stale_handle_index() {
        let mut compiled = compiled_with_update_stage();
        let id = SystemId::new(compiled.owner.clone(), 9, compiled.generation);
        assert!(matches!(
            compiled.set_system_enabled(&id, false),
            Err(crate::schedule::ScheduleError::StaleHandle)
        ));
    }
}
