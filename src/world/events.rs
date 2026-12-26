//! World event send, read, and component lifecycle emission.
//!
//! Manual and frame events honor schedule-declared emit/consume access. Structural
//! changes update query membership even when the component has no lifecycle channels.

use core::any::{type_name, TypeId};

use crate::event::{ComponentAdded, ComponentRemoved, EventReader, EventReaderStart};
use crate::world::{EventReadError, World, WorldError};

impl World {
    /// Send one instance of registered event `E`.
    pub fn send<E: Clone + 'static>(&mut self, event: E) -> Result<(), WorldError> {
        if let Some(id) = self.run_guard.declared_emit(TypeId::of::<E>(), &self.owner) {
            return self.events.storage.send(id, event);
        }
        let event_id = self
            .events
            .registry
            .id_of::<E>(&self.owner)
            .ok_or_else(|| WorldError::UnregisteredEvent {
                name: alloc::string::String::from(type_name::<E>()),
            })?;
        self.ensure_event_emit_allowed(&event_id)?;
        self.events.storage.send(&event_id, event)
    }

    /// Open a reader for registered event `E` starting at `start`.
    pub fn event_reader<E: Clone + 'static>(
        &mut self,
        start: EventReaderStart,
    ) -> Result<EventReader<E>, WorldError> {
        let event_id = self
            .events
            .registry
            .id_of::<E>(&self.owner)
            .ok_or_else(|| WorldError::UnregisteredEvent {
                name: alloc::string::String::from(type_name::<E>()),
            })?;
        self.ensure_event_consume_allowed(&event_id)?;
        self.events
            .storage
            .create_reader(self.owner.clone(), event_id, start)
    }

    /// Read the next retained event through `reader`.
    pub fn read_event<'a, E: Clone + 'static>(
        &mut self,
        reader: &'a mut EventReader<E>,
    ) -> Result<Option<&'a E>, EventReadError> {
        if !reader.event_id.has_owner(&self.owner) {
            return Err(EventReadError::OwnerMismatch {
                name: alloc::format!("event {}", reader.event_id.index()),
            });
        }
        if !self.run_guard.permits_consume(&reader.event_id) {
            return Err(EventReadError::UnregisteredEvent {
                name: alloc::format!("undeclared event {}", reader.event_id.index()),
            });
        }
        self.events.storage.read_next(&self.owner, reader)
    }

    /// Reader for component-added lifecycle events of `T`.
    /// Returns [`WorldError::ComponentLifecycleEventsDisabled`] when `T` opted out.
    pub fn on_add_reader<T: 'static>(
        &mut self,
        start: EventReaderStart,
    ) -> Result<EventReader<ComponentAdded>, WorldError> {
        let component_index = self.component_index::<T>()?;
        let event_id = self
            .events
            .lifecycle
            .added_event_id(&self.owner, component_index)
            .ok_or_else(|| WorldError::ComponentLifecycleEventsDisabled {
                name: alloc::string::String::from(type_name::<T>()),
            })?;
        self.ensure_event_consume_allowed(&event_id)?;
        self.events
            .storage
            .create_reader(self.owner.clone(), event_id, start)
    }

    /// Reader for component-removed lifecycle events of `T`.
    /// Returns [`WorldError::ComponentLifecycleEventsDisabled`] when `T` opted out.
    pub fn on_remove_reader<T: 'static>(
        &mut self,
        start: EventReaderStart,
    ) -> Result<EventReader<ComponentRemoved>, WorldError> {
        let component_index = self.component_index::<T>()?;
        let event_id = self
            .events
            .lifecycle
            .removed_event_id(&self.owner, component_index)
            .ok_or_else(|| WorldError::ComponentLifecycleEventsDisabled {
                name: alloc::string::String::from(type_name::<T>()),
            })?;
        self.ensure_event_consume_allowed(&event_id)?;
        self.events
            .storage
            .create_reader(self.owner.clone(), event_id, start)
    }

    pub(crate) fn fork_event_reader<E: Clone + 'static>(
        &mut self,
        reader: &EventReader<E>,
    ) -> Result<EventReader<E>, WorldError> {
        self.ensure_event_consume_allowed(&reader.event_id)?;
        self.events.storage.fork_reader(&self.owner, reader)
    }

    pub(crate) fn event_id_of_type(&self, type_id: TypeId) -> Option<crate::event::EventId> {
        self.events.registry.id_of_type_id(&self.owner, type_id)
    }

    pub(crate) fn event_options(
        &self,
        event_id: &crate::event::EventId,
    ) -> Option<crate::event::EventOptions> {
        self.events.registry.options(event_id)
    }

    pub(crate) fn lifecycle_event_id(
        &self,
        component_type: TypeId,
        added: bool,
    ) -> Option<crate::event::EventId> {
        let component_index = self.registry_id_of_type(component_type)?.index();
        if added {
            self.events
                .lifecycle
                .added_event_id(&self.owner, component_index)
        } else {
            self.events
                .lifecycle
                .removed_event_id(&self.owner, component_index)
        }
    }

    fn ensure_event_emit_allowed(
        &self,
        event_id: &crate::event::EventId,
    ) -> Result<(), WorldError> {
        if self.run_guard.permits_emit(event_id) {
            Ok(())
        } else {
            Err(WorldError::UnregisteredEvent {
                name: alloc::format!("undeclared event {}", event_id.index()),
            })
        }
    }

    fn ensure_event_consume_allowed(
        &self,
        event_id: &crate::event::EventId,
    ) -> Result<(), WorldError> {
        if self.run_guard.permits_consume(event_id) {
            Ok(())
        } else {
            Err(WorldError::UnregisteredEvent {
                name: alloc::format!("undeclared event {}", event_id.index()),
            })
        }
    }

    #[cfg(test)]
    pub(crate) fn set_event_sequence_for_test(
        &mut self,
        event_index: usize,
        next_sequence: u64,
        closed: bool,
    ) {
        self.events
            .storage
            .set_channel_state_for_test(event_index, next_sequence, closed);
    }

    #[allow(dead_code)]
    pub(crate) fn clear_frame_events(&mut self, operation: crate::operation::StageOperation) {
        self.events.storage.clear_frame(operation);
    }

    pub(crate) fn emit_component_added(
        &mut self,
        entity: crate::entity::EntityId,
        component_index: usize,
        is_new: bool,
    ) -> Result<(), WorldError> {
        if !is_new {
            return Ok(());
        }
        // Suppressed notifications may never follow, but the row exists.
        if let Some(tick) = self.last_added_ticks.get_mut(component_index) {
            *tick = self.change_tick;
        }
        if self.lifecycle_events_suppressed {
            return Ok(());
        }
        self.notify_component_added(entity, component_index)
    }

    /// Inlined into its two callers, which otherwise pass everything through a second call.
    #[inline(always)]
    pub(super) fn notify_component_added(
        &mut self,
        entity: crate::entity::EntityId,
        component_index: usize,
    ) -> Result<(), WorldError> {
        self.record_component_query_topology(entity, component_index);
        match self.events.lifecycle.emit_added(
            &mut self.events.storage,
            &self.owner,
            entity,
            component_index,
        ) {
            Ok(()) | Err(WorldError::EventChannelClosed) => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn emit_component_removed_if(
        &mut self,
        should_emit: bool,
        entity: crate::entity::EntityId,
        component_index: usize,
    ) -> Result<(), WorldError> {
        match should_emit {
            true => self.emit_component_removed(entity, component_index),
            false => Ok(()),
        }
    }

    pub(crate) fn emit_component_removed(
        &mut self,
        entity: crate::entity::EntityId,
        component_index: usize,
    ) -> Result<(), WorldError> {
        if self.lifecycle_events_suppressed {
            return Ok(());
        }
        self.notify_component_removed(entity, component_index)
    }

    #[inline(always)]
    pub(super) fn notify_component_removed(
        &mut self,
        entity: crate::entity::EntityId,
        component_index: usize,
    ) -> Result<(), WorldError> {
        self.record_component_query_topology(entity, component_index);
        match self.events.lifecycle.emit_removed(
            &mut self.events.storage,
            &self.owner,
            entity,
            component_index,
        ) {
            Ok(()) | Err(WorldError::EventChannelClosed) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
pub(crate) fn set_event_sequence_for_test<E: Clone + 'static>(
    world: &mut World,
    next_sequence: u64,
    closed: bool,
) -> Result<(), WorldError> {
    let event_id = world
        .events
        .registry
        .id_of::<E>(&world.owner)
        .ok_or_else(|| WorldError::UnregisteredEvent {
            name: alloc::string::String::from(type_name::<E>()),
        })?;
    world
        .events
        .storage
        .set_channel_state_for_test(event_id.index(), next_sequence, closed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::event::{EventOptions, EventReaderStart};
    use crate::world::WorldBuilder;

    #[derive(Clone, Copy)]
    struct Health(#[allow(dead_code)] i32);

    #[derive(Clone, Debug, PartialEq)]
    struct Damage(u32);

    #[test]
    fn bulk_notifications_rebase_mid_visit_and_stop_at_failed_send() {
        for adding in [true, false] {
            let mut b = WorldBuilder::new();
            b.register_component::<u8>(ComponentOptions::sparse())
                .unwrap();
            b.register_component::<u16>(ComponentOptions::sparse())
                .unwrap();
            b.register_component::<u32>(ComponentOptions::sparse())
                .unwrap();
            b.register_component::<u64>(ComponentOptions::table())
                .unwrap();
            let mut w = b.build().unwrap();
            let bundle = (0u8, 1u16, 2u32, 3u64);
            let before = w.change_tick();
            let target = (!adding).then(|| w.spawn_bundle(bundle).unwrap());
            let first = w.lifecycle_event_id(TypeId::of::<u8>(), adding).unwrap();
            let second = w.lifecycle_event_id(TypeId::of::<u16>(), adding).unwrap();
            w.events.storage.clear_channels_for_test();
            w.events
                .storage
                .ensure_channel(second.index(), crate::event::EventRetention::Manual);
            w.set_event_sequence_for_test(first.index(), 0, true);
            w.query_delta_next_sequence = u64::MAX - 1;
            let cursor = w.register_query_delta_cursor();

            let result = match target {
                None => w.spawn_bundle(bundle).map(|_| ()),
                Some(e) => w.despawn(e),
            };
            assert!(matches!(result, Err(WorldError::UnregisteredEvent { .. })));
            assert_eq!(cursor.get(), 0);
            assert_eq!(w.query_delta_next_sequence, 3);
            assert!(w
                .query_delta_changes
                .iter()
                .map(|c| c.component_index)
                .eq([0, 1, 2]));
            let e = w.entity_ids().next().unwrap();
            assert_eq!(w.get::<u8>(e).unwrap(), Some(&0));
            assert_eq!(w.get::<u64>(e).unwrap(), Some(&3));
            let spec = crate::query::QuerySpec::new().added::<u64>();
            let mut added = w
                .prepare_query1::<u8>(spec, crate::query::QueryPolicy::Prepared)
                .unwrap();
            let window = crate::query::QueryWindow::Since(before);
            assert_eq!(added.iter(&mut w, window).unwrap().count(), 1);
            if adding {
                let mut r = w
                    .on_add_reader::<u16>(EventReaderStart::OldestRetained)
                    .unwrap();
                assert_eq!(w.read_event(&mut r).unwrap().unwrap().entity, e);
            } else {
                let mut r = w
                    .on_remove_reader::<u16>(EventReaderStart::OldestRetained)
                    .unwrap();
                assert_eq!(w.read_event(&mut r).unwrap().unwrap().entity, e);
            }
        }
    }

    #[test]
    fn event_sequence_exhaustion_closes_channel_and_reader() {
        let mut builder = WorldBuilder::new();
        builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let mut world = builder.build().expect("world");
        set_event_sequence_for_test::<Damage>(&mut world, u64::MAX, false)
            .expect("registered event");
        let mut reader = world
            .event_reader::<Damage>(EventReaderStart::FromNow)
            .expect("reader");

        assert!(matches!(
            world.send(Damage(1)),
            Err(WorldError::EventChannelClosed)
        ));
        assert!(matches!(
            world.read_event(&mut reader),
            Err(EventReadError::ChannelClosed)
        ));
    }

    #[test]
    fn oldest_retained_reader_reads_near_sequence_exhaustion() {
        let mut builder = WorldBuilder::new();
        builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let mut world = builder.build().expect("world");

        set_event_sequence_for_test::<Damage>(&mut world, u64::MAX - 2, false)
            .expect("registered event");
        world.send(Damage(7)).expect("send near max");
        let mut reader = world
            .event_reader::<Damage>(EventReaderStart::OldestRetained)
            .expect("reader");

        assert_eq!(
            world.read_event(&mut reader).expect("read").cloned(),
            Some(Damage(7))
        );
    }

    #[test]
    fn event_sequence_test_support_rejects_unregistered_channels() {
        let mut world = WorldBuilder::new().build().expect("world");
        assert!(matches!(
            set_event_sequence_for_test::<Damage>(&mut world, 0, false),
            Err(WorldError::UnregisteredEvent { .. })
        ));
    }

    #[test]
    fn event_reader_rejects_unregistered_event_type() {
        let mut world = WorldBuilder::new().build().expect("world");
        assert!(matches!(
            world.event_reader::<Health>(EventReaderStart::OldestRetained),
            Err(WorldError::UnregisteredEvent { .. })
        ));
    }

    #[test]
    fn lifecycle_readers_reject_unregistered_components() {
        let mut world = WorldBuilder::new().build().expect("world");
        assert!(matches!(
            world.on_add_reader::<Health>(EventReaderStart::OldestRetained),
            Err(WorldError::UnregisteredComponent { .. })
        ));
        assert!(matches!(
            world.on_remove_reader::<Health>(EventReaderStart::OldestRetained),
            Err(WorldError::UnregisteredComponent { .. })
        ));
    }

    #[test]
    fn emit_component_added_propagates_non_closed_send_errors() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("register");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("spawn");
        world.events.storage.clear_channels_for_test();
        assert!(matches!(
            world.emit_component_added(entity, 0, true),
            Err(WorldError::UnregisteredEvent { .. })
        ));
    }

    #[test]
    fn emit_component_removed_if_skips_emit_when_not_requested() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("register");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Health(1)).expect("insert");
        let mut reader = world
            .on_remove_reader::<Health>(EventReaderStart::OldestRetained)
            .expect("reader");

        world
            .emit_component_removed_if(false, entity, 0)
            .expect("skip emit");
        assert!(world
            .read_event(&mut reader)
            .expect("read after skip")
            .is_none());

        world.lifecycle_events_suppressed = true;
        assert!(world.remove::<Health>(entity).expect("remove").is_some());
        assert!(world.read_event(&mut reader).expect("suppressed").is_none());
        world.lifecycle_events_suppressed = false;
        world
            .emit_component_removed_if(true, entity, 0)
            .expect("emit");
        let event = world
            .read_event(&mut reader)
            .expect("read after emit")
            .expect("removed event");
        assert_eq!(event.entity, entity);
    }

    #[test]
    fn emit_component_removed_propagates_non_closed_send_errors() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("register");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("spawn");
        world.insert(entity, Health(1)).expect("insert");
        world.events.storage.clear_channels_for_test();
        assert!(matches!(
            world.emit_component_removed(entity, 0),
            Err(WorldError::UnregisteredEvent { .. })
        ));
    }
}
