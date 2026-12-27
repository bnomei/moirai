//! Component lifecycle event payloads and per-component channel wiring.
//!
//! Enabled components have paired [`ComponentAdded`] and [`ComponentRemoved`] channels.
//! Disabled indices have no channels, including holes before later enabled components.

use alloc::vec::Vec;

use crate::component::ComponentId;
use crate::entity::EntityId;
use crate::event::queue::EventStorage;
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

/// Payload emitted after a component removal commits.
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

    /// The builder gives lifecycle channels frame retention, so no push looks for a bound. A channel
    /// that ran out of sequence numbers is closed and takes no more events.
    #[inline(always)]
    pub fn emit_added(
        &self,
        storage: &mut EventStorage,
        owner: &WorldOwner,
        entity: EntityId,
        component_index: usize,
    ) {
        let Some(event_index) = self
            .added_event_indices
            .get(component_index)
            .and_then(|id| *id)
        else {
            return;
        };
        let component = ComponentId::new(owner.clone(), component_index as u32);
        if let Some(channel) = storage.admit(event_index as usize) {
            channel.push_unbounded(ComponentAdded { entity, component });
        }
    }

    #[inline(always)]
    pub fn emit_removed(
        &self,
        storage: &mut EventStorage,
        owner: &WorldOwner,
        entity: EntityId,
        component_index: usize,
    ) {
        let Some(event_index) = self
            .removed_event_indices
            .get(component_index)
            .and_then(|id| *id)
        else {
            return;
        };
        let component = ComponentId::new(owner.clone(), component_index as u32);
        if let Some(channel) = storage.admit(event_index as usize) {
            channel.push_unbounded(ComponentRemoved { entity, component });
        }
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
    use crate::component::ComponentId;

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

    #[test]
    fn emit_without_lifecycle_channel_is_noop() {
        let owner = WorldOwner::new();
        let lifecycle = ComponentLifecycleRegistry::new();
        let mut storage = EventStorage::new(0);
        let entity = EntityId::from_parts(0, 1);
        lifecycle.emit_added(&mut storage, &owner, entity, 0);
        lifecycle.emit_removed(&mut storage, &owner, entity, 0);
    }

    #[test]
    fn register_component_opens_sparse_lifecycle_slots() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        let mut lifecycle = ComponentLifecycleRegistry::new();
        lifecycle
            .register_component(&mut registry, &owner, 4)
            .expect("register");
        let mut storage = EventStorage::from_retentions(registry.retentions());
        assert!(lifecycle.added_event_id(&owner, 3).is_none());
        assert!(lifecycle.removed_event_id(&owner, 3).is_none());
        let entity = EntityId::from_parts(0, 1);
        let component = ComponentId::new(owner.clone(), 4);
        let added = lifecycle.added_event_id(&owner, 4).expect("added");
        storage
            .send(
                added.index(),
                ComponentAdded {
                    entity,
                    component: component.clone(),
                },
            )
            .expect("send added");
    }

    #[test]
    fn storage_opens_registered_lifecycle_events() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        let mut lifecycle = ComponentLifecycleRegistry::new();
        lifecycle
            .register_component(&mut registry, &owner, 0)
            .expect("register");
        let mut storage = EventStorage::from_retentions(registry.retentions());
        let entity = EntityId::from_parts(0, 1);
        let component = ComponentId::new(owner.clone(), 0);
        let added = lifecycle.added_event_id(&owner, 0).expect("added");
        storage
            .send(
                added.index(),
                ComponentAdded {
                    entity,
                    component: component.clone(),
                },
            )
            .expect("send added");
        let removed = lifecycle.removed_event_id(&owner, 0).expect("removed");
        storage
            .send(removed.index(), ComponentRemoved { entity, component })
            .expect("send removed");

        lifecycle.clear_added_event_for_test(0);
        lifecycle.clear_removed_event_for_test(0);
        assert!(lifecycle.added_event_id(&owner, 0).is_none());
        assert!(lifecycle.removed_event_id(&owner, 0).is_none());
        lifecycle.clear_added_event_for_test(99);
        lifecycle.clear_removed_event_for_test(99);
    }
}
