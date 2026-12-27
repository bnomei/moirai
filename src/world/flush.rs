//! Deferred [`Commands`](crate::command::Commands) flush and discard for an idle [`World`].
//!
//! [`World::flush`] preflights queued structural operations, issues one change tick for
//! the batch, and applies operations in order. A commit error or panic can leave earlier
//! operations applied; preflight does not provide rollback.

use crate::world::{FlushReport, World, WorldError};

impl World {
    /// Whether the deferred command queue contains unflushed operations.
    pub fn has_pending_commands(&self) -> bool {
        !self.command_queue.is_empty()
    }

    /// Commit all queued commands when the world is idle.
    ///
    /// Preflight rejects invalid batches before applying operations. Commit errors and
    /// panics do not roll back operations already applied.
    pub fn flush(&mut self) -> Result<FlushReport, WorldError> {
        if !self.run_guard.is_idle() {
            return Err(WorldError::FlushDuringRun);
        }
        self.flush_commands()
    }

    /// Drop queued commands and release reserved entity slots.
    pub fn discard_commands(&mut self) -> Result<(), WorldError> {
        if !self.run_guard.is_idle() {
            return Err(WorldError::DiscardDuringRun);
        }
        self.command_queue.discard(&mut self.allocator)
    }

    pub(crate) fn flush_commands(&mut self) -> Result<FlushReport, WorldError> {
        if self.command_queue.is_empty() {
            return Ok(FlushReport {
                commands_applied: 0,
                change_tick: self.change_tick,
            });
        }
        self.flush_nonempty()
    }

    // Keep preflight scratch off the empty flush path.
    #[inline(never)]
    fn flush_nonempty(&mut self) -> Result<FlushReport, WorldError> {
        self.ensure_mutable()?;
        let mut preflight_scratch = self.command_queue.take_preflight_scratch();
        let preflight = self.command_queue.preflight(self, &mut preflight_scratch);
        self.command_queue
            .restore_preflight_scratch(preflight_scratch);
        if let Err(error) = preflight {
            self.command_queue.discard(&mut self.allocator)?;
            return Err(WorldError::from(error));
        }
        let tick = match self.issue_change_tick() {
            Ok(tick) => tick,
            Err(error) => {
                self.command_queue.discard(&mut self.allocator)?;
                return Err(error);
            }
        };
        let applied = match self.commit_command_ops(tick) {
            Ok(applied) => applied,
            Err(error) => {
                self.command_queue.discard(&mut self.allocator)?;
                return Err(error);
            }
        };
        Ok(FlushReport {
            commands_applied: applied,
            change_tick: tick,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::operation::StageOperation;
    #[cfg(feature = "testkit")]
    use crate::time::ChangeTick;
    use crate::world::WorldBuilder;

    #[derive(Clone, Copy)]
    struct Health(#[allow(dead_code)] i32);

    #[test]
    fn flush_and_discard_reject_during_run() {
        let mut world = WorldBuilder::new().build().expect("world");
        world.begin_run(StageOperation::Update).expect("begin");
        assert!(matches!(world.flush(), Err(WorldError::FlushDuringRun)));
        assert!(matches!(
            world.discard_commands(),
            Err(WorldError::DiscardDuringRun)
        ));
        world.end_run();
    }

    #[test]
    #[cfg(feature = "testkit")]
    fn flush_discards_commands_when_change_tick_exhausted() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("register");
        let mut world = builder.build().expect("world");
        let _ = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX));
        assert!(matches!(
            world.flush(),
            Err(WorldError::ChangeTickExhausted)
        ));
        assert!(!world.has_pending_commands());
    }

    #[test]
    fn flush_discards_commands_when_commit_fails() {
        let mut world = WorldBuilder::new().build().expect("world");
        let reserved = world
            .commands()
            .expect("commands")
            .spawn()
            .expect("reserve");
        world
            .allocator_mut()
            .set_generation_for_test(reserved, u32::MAX);
        world.command_queue_mut().recheck_all();
        assert!(matches!(world.flush(), Err(WorldError::StaleEntity { .. })));
    }

    #[test]
    fn flush_discards_commands_when_a_commit_fails() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("register");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("spawn");
        world
            .allocator_mut()
            .set_generation_for_test(entity, u32::MAX);
        let exhausted = world.entity_from_slot(entity.slot());
        let mut commands = world.commands().expect("commands");
        commands.despawn(exhausted).expect("queue");
        let spawned = commands.spawn().expect("reserve");
        commands.insert(spawned, Health(1)).expect("queue");
        assert!(matches!(world.flush(), Err(WorldError::Allocator(_))));
        assert!(!world.has_pending_commands());
    }

    #[test]
    fn command_scratch_is_capped_after_a_large_successful_flush() {
        let mut world = WorldBuilder::new().build().expect("world");
        {
            let mut commands = world.commands().expect("commands");
            for _ in 0..16_384 {
                let entity = commands.spawn().expect("reserve");
                commands.despawn(entity).expect("despawn");
            }
        }

        let report = world.flush().expect("flush burst");
        assert_eq!(report.commands_applied, 32_768);
        assert!(world.command_queue.retained_scratch_bytes_for_test() <= 256 * 1024);
    }
}
