//! Side effects available during query traversal callbacks.
//!
//! [`QueryCommands`] enqueues deferred spawn, despawn, insert, remove, and bundle operations.
//! [`QueryEffects`] also exposes declared event emission when the active stage permits it.

use alloc::string::String;
use core::any::{type_name, TypeId};

use crate::command::{CommandOp, CommandQueue};
use crate::entity::{EntityAllocator, EntityId};
use crate::operation::StageOperation;
use crate::query::QueryError;
use crate::world::guard::RunGuard;
use crate::world::query::filter::RowTest;
use crate::world::{Bundle, BundleWriter, WorldError, WorldEvents, WorldOwner};

/// Deferred structural commands available while a query callback runs.
pub struct QueryCommands<'w> {
    allocator: &'w mut EntityAllocator,
    queue: &'w mut CommandQueue,
}

impl<'w> QueryCommands<'w> {
    /// Reserves a new entity id and queues a deferred spawn.
    pub fn spawn(&mut self) -> Result<EntityId, QueryError> {
        let entity = self.allocator.reserve();
        self.queue.push(CommandOp::SpawnReserved { entity });
        Ok(entity)
    }

    /// Queues a deferred despawn when the target is live or reserved.
    pub fn despawn(&mut self, entity: EntityId) -> Result<(), QueryError> {
        self.ensure_target(entity)?;
        self.queue.push(CommandOp::Despawn { entity });
        Ok(())
    }

    /// Queues a deferred component insert for a live or reserved entity.
    pub fn insert<T: 'static>(&mut self, entity: EntityId, value: T) -> Result<(), QueryError> {
        self.ensure_target(entity)?;
        self.queue
            .enqueue_insert(entity, value)
            .map_err(map_command_error)
    }

    /// Queues a deferred component removal for a live or reserved entity.
    pub fn remove<T: 'static>(&mut self, entity: EntityId) -> Result<(), QueryError> {
        self.ensure_target(entity)?;
        self.queue
            .enqueue_remove::<T>(entity)
            .map_err(map_command_error)
    }

    /// Queues a deferred bundle write for a live or reserved entity.
    pub fn insert_bundle<B: Bundle>(
        &mut self,
        entity: EntityId,
        bundle: B,
    ) -> Result<(), QueryError> {
        self.ensure_target(entity)?;
        let queue_len = self.queue.checkpoint();
        match bundle.write(&mut BundleWriter::for_validated_target(self.queue, entity)) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.queue.truncate(queue_len);
                Err(map_command_error(error))
            }
        }
    }

    fn ensure_target(&self, entity: EntityId) -> Result<(), QueryError> {
        if self.allocator.is_alive(entity) || self.allocator.is_reserved(entity) {
            Ok(())
        } else {
            Err(QueryError::CommandRejected {
                detail: alloc::format!("stale command target {entity:?}"),
            })
        }
    }
}

/// Borrow-checked side-effect surface for prepared and eager query callbacks.
pub struct QueryEffects<'w> {
    owner: WorldOwner,
    run_guard: &'w RunGuard,
    command_queue: &'w mut CommandQueue,
    allocator: &'w mut EntityAllocator,
    events: &'w mut WorldEvents,
}

impl<'w> QueryEffects<'w> {
    pub(crate) fn from_parts(
        command_queue: &'w mut CommandQueue,
        allocator: &'w mut EntityAllocator,
        events: &'w mut WorldEvents,
        run_guard: &'w RunGuard,
        owner: WorldOwner,
    ) -> Self {
        Self {
            owner,
            run_guard,
            command_queue,
            allocator,
            events,
        }
    }

    /// The entity that owns a row, for a visit whose callback also holds these effects.
    #[inline]
    pub(crate) fn row_entity(&self, slot: u32) -> EntityId {
        self.allocator.row_entity(slot)
    }

    /// Which of the next rows pass `test`, as in [`RowTest::passing`]. Queued commands cannot
    /// change the answer.
    #[inline(always)]
    pub(crate) fn passing(&self, test: &RowTest<'_>, slots: &[u32]) -> u32 {
        test.passing(self.allocator.stores(), slots)
    }

    /// Structural commands when the active stage operation is `Update`.
    pub fn commands(&mut self) -> Result<QueryCommands<'_>, QueryError> {
        match self.run_guard.operation() {
            Some(StageOperation::Update) => {}
            Some(StageOperation::Render) => {
                return Err(QueryError::BorrowConflict {
                    detail: String::from("structural commands are unavailable during Render"),
                });
            }
            None => {
                return Err(QueryError::BorrowConflict {
                    detail: String::from(
                        "structural commands require an active Update operation context",
                    ),
                });
            }
        }
        Ok(QueryCommands {
            allocator: self.allocator,
            queue: self.command_queue,
        })
    }

    /// Emits a declared event when the active run guard permits that event id.
    pub fn send<E: Clone + 'static>(&mut self, event: E) -> Result<(), QueryError> {
        let resolved;
        let id = if let Some(id) = self.run_guard.declared_emit(TypeId::of::<E>(), &self.owner) {
            id
        } else {
            resolved = self
                .events
                .registry
                .id_of::<E>(&self.owner)
                .ok_or_else(|| QueryError::WrongQuery {
                    detail: alloc::format!("unregistered event {}", type_name::<E>()),
                })?;
            if !self.run_guard.permits_emit(&resolved) {
                return Err(QueryError::WrongQuery {
                    detail: alloc::format!("undeclared event {}", resolved.index()),
                });
            }
            &resolved
        };
        self.events
            .storage
            .send(id.index(), event)
            .map_err(|error| QueryError::WrongQuery {
                detail: alloc::format!("{error:?}"),
            })
    }
}

fn map_command_error(error: WorldError) -> QueryError {
    QueryError::CommandRejected {
        detail: alloc::format!("{error:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn send_ok_path_propagates_success() {
        use crate::component::ComponentOptions;
        use crate::event::{EventOptions, EventReaderStart};
        use crate::operation::StageOperation;
        use crate::world::WorldBuilder;

        #[derive(Clone, Copy, Debug, PartialEq)]
        struct Ping(u8);

        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Ping>(ComponentOptions::sparse())
            .expect("component");
        builder
            .add_event::<Ping>(EventOptions::frame(StageOperation::Update))
            .expect("event");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Ping(1)).expect("insert");
        let mut reader = world
            .event_reader::<Ping>(EventReaderStart::OldestRetained)
            .expect("reader");
        world.begin_run(StageOperation::Update).expect("begin");
        world
            .for_each_mut_with_effects::<Ping>(
                &crate::query::QuerySpec::new(),
                crate::query::QueryParams::new(),
                |_, _, effects| effects.send(Ping(2)).map(|_| ()),
            )
            .expect("send");
        world.end_run();
        assert_eq!(
            world.read_event(&mut reader).expect("read").map(|p| p.0),
            Some(2)
        );
        assert!(world.read_event(&mut reader).expect("drain").is_none());
    }

    #[test]
    fn send_maps_closed_channel_errors() {
        use crate::component::ComponentOptions;
        use crate::event::EventOptions;
        use crate::operation::StageOperation;
        use crate::world::WorldBuilder;

        #[derive(Clone, Copy)]
        struct Ping(#[allow(dead_code)] u8);

        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Ping>(ComponentOptions::sparse())
            .expect("component");
        builder
            .add_event::<Ping>(EventOptions::frame(StageOperation::Update))
            .expect("event");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Ping(1)).expect("insert");
        world.set_event_sequence_for_test(2, 0, true);
        world.begin_run(StageOperation::Update).expect("begin");
        let err = world
            .for_each_mut_with_effects::<Ping>(
                &crate::query::QuerySpec::new(),
                crate::query::QueryParams::new(),
                |_, _, effects| effects.send(Ping(2)).map(|_| ()),
            )
            .expect_err("closed");
        world.end_run();
        assert!(matches!(err, QueryError::WrongQuery { .. }));
    }

    #[test]
    fn query_commands_reject_stale_targets() {
        use crate::component::ComponentOptions;
        use crate::operation::StageOperation;
        use crate::query::{QueryPolicy, QuerySpec, QueryWindow};
        use crate::world::WorldBuilder;

        #[derive(Clone, Copy)]
        struct Marker;

        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Marker>(ComponentOptions::sparse())
            .expect("marker");
        let mut world = builder.build().expect("world");
        let live = world.spawn().expect("live");
        world.insert(live, Marker).expect("marker");
        let stale = world.spawn().expect("stale");
        world.despawn(stale).expect("despawn");
        let mut query = world
            .prepare_query1::<Marker>(QuerySpec::new(), QueryPolicy::Prepared)
            .expect("prepare");

        world.begin_run(StageOperation::Update).expect("begin");
        let error = query
            .for_each_mut_with_effects(&mut world, QueryWindow::All, |_, _, effects| {
                effects.commands()?.despawn(stale)
            })
            .expect_err("stale command target");
        world.end_run();
        assert!(matches!(error, QueryError::CommandRejected { .. }));
    }
}
