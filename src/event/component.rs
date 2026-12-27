//! Addition and removal notifications for registered components.
//!
//! Enabled components have paired [`ComponentAdded`] and [`ComponentRemoved`] channels.
//! Disabling notifications leaves a gap at that component's index.
//! Both channels use frame retention. Exhausting a channel's sequence numbers stops
//! notifications without rolling back the structural change.

use alloc::vec::Vec;
use core::any::Any;

use crate::component::ComponentId;
use crate::entity::EntityId;
use crate::event::queue::Span;
use crate::event::registry::{EventId, EventOptions, EventRegistrationError, EventRegistry};
use crate::operation::StageOperation;
use crate::world::WorldOwner;

/// Payload emitted after a component addition commits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComponentAdded {
    /// Entity that received the component.
    pub entity: EntityId,
    /// Registered component handle for the added type.
    pub component: ComponentId,
}

/// Component-removal notification, emitted before destruction when removal drops the value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComponentRemoved {
    /// Entity that lost the component.
    pub entity: EntityId,
    /// Registered component handle for the removed type.
    pub component: ComponentId,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum LifecycleKind {
    Added,
    Removed,
}

/// Entities that gained, or lost, one component since the last frame cleanup, oldest first.
/// Their notifications share the component, and follow each other in sequence.
#[derive(Default)]
pub(crate) struct LifecycleChannel {
    entities: Vec<u64>,
    /// Sequence numbers left when the frame began; always 0 without notifications.
    left: u64,
    closed: bool,
}

impl LifecycleChannel {
    pub fn open(&mut self) {
        self.left = u64::MAX;
    }

    /// Sends a notification, unless the channel has no sequence number left.
    /// Returns whether it is the first one of its frame.
    #[inline(always)]
    pub fn notify(&mut self, entity: EntityId) -> bool {
        let sent = self.entities.len();
        if sent as u64 == self.left {
            self.closed = true;
            return false;
        }
        self.entities.push(entity.packed());
        sent == 0
    }

    pub fn clear(&mut self) {
        self.left -= self.entities.len() as u64;
        self.entities.clear();
    }

    pub fn span(&self) -> Span {
        Span {
            oldest_retained: u64::MAX - self.left,
            active_len: self.entities.len(),
            closed: self.closed,
        }
    }

    /// The notification at a position, if `E` is the payload type of the channel.
    pub fn read<E: Clone + 'static>(
        &self,
        at: usize,
        owner: &WorldOwner,
        component: u32,
        kind: LifecycleKind,
    ) -> Option<E> {
        let entity = EntityId::from_packed(owner.token(), self.entities[at]);
        let component = ComponentId::new(owner.clone(), component);
        match kind {
            LifecycleKind::Added => cast(ComponentAdded { entity, component }),
            LifecycleKind::Removed => cast(ComponentRemoved { entity, component }),
        }
    }

    #[cfg(test)]
    pub fn set_state_for_test(&mut self, next_sequence: u64, closed: bool) {
        assert!(self.entities.is_empty());
        self.left = u64::MAX - next_sequence;
        self.closed = closed;
    }
}

fn cast<E: Clone + 'static>(event: impl Any) -> Option<E> {
    (&event as &dyn Any).downcast_ref().cloned()
}

pub(crate) struct ComponentLifecycleRegistry {
    added_event_indices: Vec<Option<u32>>,
    removed_event_indices: Vec<Option<u32>>,
}

impl ComponentLifecycleRegistry {
    pub fn new() -> Self {
        Self {
            added_event_indices: Vec::new(),
            removed_event_indices: Vec::new(),
        }
    }

    pub fn register_component(
        &mut self,
        registry: &mut EventRegistry,
        owner: &WorldOwner,
        component_index: usize,
    ) -> Result<(), EventRegistrationError> {
        self.ensure_slots(component_index);
        if self.added_event_indices[component_index].is_none() {
            let id = registry
                .register_lifecycle::<ComponentAdded>(
                    owner,
                    component_index,
                    LifecycleKind::Added,
                    EventOptions::frame(StageOperation::Update),
                )
                .expect("lifecycle added registration is infallible");
            self.added_event_indices[component_index] = Some(id.index() as u32);
        }
        if self.removed_event_indices[component_index].is_none() {
            let id = registry
                .register_lifecycle::<ComponentRemoved>(
                    owner,
                    component_index,
                    LifecycleKind::Removed,
                    EventOptions::frame(StageOperation::Update),
                )
                .expect("lifecycle removed registration is infallible");
            self.removed_event_indices[component_index] = Some(id.index() as u32);
        }
        Ok(())
    }

    pub fn added_event_id(&self, owner: &WorldOwner, component_index: usize) -> Option<EventId> {
        self.added_event_indices
            .get(component_index)
            .and_then(|index| *index)
            .map(|index| EventId::new(owner.clone(), index))
    }

    pub fn removed_event_id(&self, owner: &WorldOwner, component_index: usize) -> Option<EventId> {
        self.removed_event_indices
            .get(component_index)
            .and_then(|index| *index)
            .map(|index| EventId::new(owner.clone(), index))
    }

    fn ensure_slots(&mut self, component_index: usize) {
        while self.added_event_indices.len() <= component_index {
            self.added_event_indices.push(None);
            self.removed_event_indices.push(None);
        }
    }

    #[cfg(test)]
    pub(crate) fn clear_added_event_for_test(&mut self, component_index: usize) {
        if let Some(slot) = self.added_event_indices.get_mut(component_index) {
            *slot = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn clear_removed_event_for_test(&mut self, component_index: usize) {
        if let Some(slot) = self.removed_event_indices.get_mut(component_index) {
            *slot = None;
        }
    }
}

impl Default for ComponentLifecycleRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::queue::{EventReader, EventStorage};
    use crate::event::EventReaderStart;
    use crate::world::{EventReadError, WorldError};

    #[test]
    fn default_registry_has_no_slots() {
        let registry = ComponentLifecycleRegistry::default();
        assert!(registry.added_event_id(&WorldOwner::new(), 0).is_none());
    }

    #[test]
    fn register_component_is_idempotent_for_same_index() {
        let owner = WorldOwner::new();
        let mut events = EventRegistry::new();
        let mut lifecycle = ComponentLifecycleRegistry::new();
        lifecycle
            .register_component(&mut events, &owner, 0)
            .expect("first");
        lifecycle
            .register_component(&mut events, &owner, 0)
            .expect("repeat");
        assert_eq!(events.len(), 2);
    }

    fn reader<E: Clone + 'static>(
        storage: &EventStorage,
        owner: &WorldOwner,
        id: EventId,
    ) -> EventReader<E> {
        storage
            .create_reader(owner.clone(), id, EventReaderStart::OldestRetained)
            .expect("reader")
    }

    #[test]
    fn notifying_without_a_channel_is_noop() {
        let mut storage = EventStorage::new(0);
        let entity = EntityId::from_parts(0, 1);
        storage.notify(LifecycleKind::Added, entity, 0);
        storage.notify(LifecycleKind::Removed, entity, 0);
    }

    #[test]
    fn registered_components_notify_beside_a_gap() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        let mut lifecycle = ComponentLifecycleRegistry::new();
        lifecycle
            .register_component(&mut registry, &owner, 4)
            .expect("register");
        assert!(lifecycle.added_event_id(&owner, 3).is_none());
        assert!(lifecycle.removed_event_id(&owner, 3).is_none());
        let added = lifecycle.added_event_id(&owner, 4).expect("added");
        let removed = lifecycle.removed_event_id(&owner, 4).expect("removed");

        let mut storage = EventStorage::from_registry(&registry);
        let entity = |slot| EntityId::from_owned_parts(owner.token(), slot, 7);
        let component = ComponentId::new(owner.clone(), 4);
        for index in [3, 4] {
            storage.notify(LifecycleKind::Added, entity(1), index);
            storage.notify(LifecycleKind::Removed, entity(2), index);
        }
        // Only the world notifies, so nothing can be sent to a lifecycle channel.
        assert_eq!(
            storage.send(added.index(), 0),
            Err(WorldError::EventChannelClosed)
        );
        let mut added = reader(&storage, &owner, added);
        let expected = ComponentAdded {
            entity: entity(1),
            component: component.clone(),
        };
        assert_eq!(storage.read_next(&mut added), Ok(Some(&expected)));
        assert_eq!(storage.read_next(&mut added), Ok(None));
        let mut wrong = reader::<ComponentAdded>(&storage, &owner, removed.clone());
        assert!(storage.read_next(&mut wrong).is_err());
        let mut removed = reader(&storage, &owner, removed);
        let expected = ComponentRemoved {
            entity: entity(2),
            component,
        };
        assert_eq!(storage.read_next(&mut removed), Ok(Some(&expected)));
        assert_eq!(storage.read_next(&mut removed), Ok(None));
    }

    #[test]
    fn an_exhausted_channel_closes_after_its_last_notification() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        let mut lifecycle = ComponentLifecycleRegistry::new();
        lifecycle
            .register_component(&mut registry, &owner, 0)
            .expect("register");
        let id = lifecycle.added_event_id(&owner, 0).expect("added");
        let mut storage = EventStorage::from_registry(&registry);
        storage.set_channel_state_for_test(id.index(), u64::MAX - 2, false);
        let mut slow = reader::<ComponentAdded>(&storage, &owner, id.clone());
        let mut fast = reader::<ComponentAdded>(&storage, &owner, id);
        for slot in 0..3 {
            assert_eq!(storage.read_next(&mut fast), Ok(None));
            storage.notify(LifecycleKind::Added, EntityId::from_parts(slot, 1), 0);
            if slot < 2 {
                let event = storage.read_next(&mut fast).expect("open").expect("event");
                assert_eq!(event.entity.slot(), slot);
            }
        }
        let closed = Err(EventReadError::ChannelClosed);
        assert_eq!(storage.read_next(&mut fast), closed);
        storage.clear_frame(StageOperation::Update);
        let lagged = Err(EventReadError::Lagged { dropped: 2 });
        assert_eq!(storage.read_next(&mut slow), lagged);
        assert_eq!(storage.read_next(&mut slow), closed);

        lifecycle.clear_added_event_for_test(0);
        lifecycle.clear_removed_event_for_test(0);
        assert!(lifecycle.added_event_id(&owner, 0).is_none());
        assert!(lifecycle.removed_event_id(&owner, 0).is_none());
        lifecycle.clear_added_event_for_test(99);
        lifecycle.clear_removed_event_for_test(99);
    }
}
