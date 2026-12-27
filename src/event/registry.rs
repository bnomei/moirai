//! Checked event registration table and retention policy for one [`crate::world::World`].
//!
//! Ordinary events are looked up by payload type. Lifecycle channels are registered alongside
//! component indices and are excluded from ordinary type lookup.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::any::{type_name, TypeId};

use crate::event::component::LifecycleKind;
use crate::operation::StageOperation;
use crate::world::WorldOwner;

/// Dense registry-local event handle scoped to one world owner.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct EventId {
    owner: WorldOwner,
    index: u32,
}

/// How long event payloads remain readable before pruning or frame cleanup.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EventRetention {
    /// Cleared at the end of one [`crate::operation::StageOperation`] pass.
    Frame(StageOperation),
    /// Retained without automatic pruning for the lifetime of the channel.
    Manual,
    /// Retains at most `capacity` newest payloads; slow readers may lag.
    Bounded(usize),
}

/// Registration-time event retention and source policy.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct EventOptions {
    retention: EventRetention,
    external_source: bool,
}

impl EventOptions {
    /// Frame-scoped retention cleared after the given host operation finishes.
    pub fn frame(operation: StageOperation) -> Self {
        Self {
            retention: EventRetention::Frame(operation),
            external_source: false,
        }
    }

    /// Retention without automatic pruning for the lifetime of the channel.
    pub fn manual() -> Self {
        Self {
            retention: EventRetention::Manual,
            external_source: false,
        }
    }

    /// Bounded ring retention keeping the newest `capacity` payloads.
    pub fn bounded(capacity: usize) -> Result<Self, EventRegistrationError> {
        if capacity == 0 {
            return Err(EventRegistrationError::InvalidCapacity);
        }
        Ok(Self {
            retention: EventRetention::Bounded(capacity),
            external_source: false,
        })
    }

    /// Marks the event as originating outside in-world producers for schedule validation.
    pub fn external_source(mut self) -> Self {
        self.external_source = true;
        self
    }

    pub(crate) fn retention(self) -> EventRetention {
        self.retention
    }

    #[allow(dead_code)]
    pub(crate) fn is_external_source(self) -> bool {
        self.external_source
    }
}

/// Event registration conflict or invalid retention input.
#[non_exhaustive]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EventRegistrationError {
    /// The same payload type or name was registered with incompatible options.
    TypeConflict {
        /// Registration name associated with the conflict.
        name: String,
        /// Existing entry name.
        existing: String,
        /// Requested entry name.
        requested: String,
    },
    /// Bounded retention capacity must be nonzero.
    InvalidCapacity,
}

impl EventRegistrationError {
    fn type_conflict(existing: String, requested: &str) -> Self {
        Self::TypeConflict {
            name: requested.to_string(),
            existing,
            requested: requested.to_string(),
        }
    }
}

#[derive(Copy, Clone)]
enum EventName {
    Ordinary(&'static str),
    Lifecycle(LifecycleKind, usize),
}

impl EventName {
    fn render(self) -> String {
        match self {
            Self::Ordinary(name) => name.to_string(),
            Self::Lifecycle(kind, index) => alloc::format!("__lifecycle_{kind:?}_{index}"),
        }
    }
}

struct EventEntry {
    name: EventName,
    type_id: TypeId,
    options: EventOptions,
}

pub(crate) struct EventRegistry {
    entries: Vec<EventEntry>,
    ordinary_by_type: BTreeMap<TypeId, u32>,
}

const LINEAR_TYPE_LOOKUP_PREFIX: usize = 16;

impl EventId {
    pub(crate) fn new(owner: WorldOwner, index: u32) -> Self {
        Self { owner, index }
    }

    /// Dense registry index for diagnostics and channel lookup.
    pub fn index(&self) -> usize {
        self.index as usize
    }

    pub(crate) fn has_owner(&self, owner: &WorldOwner) -> bool {
        self.owner.same(owner)
    }

    pub(crate) fn validate_owner(&self, owner: &WorldOwner) -> Result<(), EventRegistrationError> {
        if self.has_owner(owner) {
            Ok(())
        } else {
            Err(EventRegistrationError::TypeConflict {
                name: String::from("<event>"),
                existing: String::from("different world"),
                requested: String::from("different world"),
            })
        }
    }
}

impl EventRegistry {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            ordinary_by_type: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Retention of each event, or the component whose lifecycle it reports.
    pub fn channels(
        &self,
    ) -> impl Iterator<Item = Result<EventRetention, (LifecycleKind, usize)>> + '_ {
        self.entries.iter().map(|entry| match entry.name {
            EventName::Ordinary(_) => Ok(entry.options.retention()),
            EventName::Lifecycle(kind, component) => Err((kind, component)),
        })
    }

    pub fn register<E: Clone + 'static>(
        &mut self,
        owner: &WorldOwner,
        options: EventOptions,
    ) -> Result<EventId, EventRegistrationError> {
        let name = type_name::<E>();
        let type_id = TypeId::of::<E>();
        if let Some(index) = self.ordinary_index_of_type_id(type_id) {
            let entry = &self.entries[index as usize];
            if entry.options == options {
                return Ok(EventId::new(owner.clone(), index));
            }
            return Err(EventRegistrationError::type_conflict(
                entry.name.render(),
                name,
            ));
        }
        if self.contains_name(name) {
            return Err(EventRegistrationError::type_conflict(
                name.to_string(),
                name,
            ));
        }
        let index = self.entries.len() as u32;
        self.entries.push(EventEntry {
            name: EventName::Ordinary(name),
            type_id,
            options,
        });
        if index as usize >= LINEAR_TYPE_LOOKUP_PREFIX {
            self.ordinary_by_type.insert(type_id, index);
        }
        Ok(EventId::new(owner.clone(), index))
    }

    fn contains_name(&self, name: &str) -> bool {
        let check_lifecycle = name.starts_with("__lifecycle_");
        self.entries.iter().any(|entry| match entry.name {
            EventName::Ordinary(existing) => existing == name,
            EventName::Lifecycle(..) => check_lifecycle && entry.name.render() == name,
        })
    }

    pub(crate) fn register_lifecycle<E: Clone + 'static>(
        &mut self,
        owner: &WorldOwner,
        component_index: usize,
        kind: LifecycleKind,
        options: EventOptions,
    ) -> Result<EventId, EventRegistrationError> {
        let type_id = TypeId::of::<E>();
        let index = self.entries.len() as u32;
        self.entries.push(EventEntry {
            name: EventName::Lifecycle(kind, component_index),
            type_id,
            options,
        });
        Ok(EventId::new(owner.clone(), index))
    }

    pub fn options(&self, id: &EventId) -> Option<EventOptions> {
        self.entries.get(id.index()).map(|entry| entry.options)
    }

    #[allow(dead_code)]
    pub fn type_id(&self, id: &EventId) -> Option<TypeId> {
        self.entries.get(id.index()).map(|entry| entry.type_id)
    }

    pub fn id_of<E: Clone + 'static>(&self, owner: &WorldOwner) -> Option<EventId> {
        self.id_of_type_id(owner, TypeId::of::<E>())
    }

    pub(crate) fn id_of_type_id(&self, owner: &WorldOwner, type_id: TypeId) -> Option<EventId> {
        self.ordinary_index_of_type_id(type_id)
            .map(|index| EventId::new(owner.clone(), index))
    }

    fn ordinary_index_of_type_id(&self, type_id: TypeId) -> Option<u32> {
        for (index, entry) in self
            .entries
            .iter()
            .take(LINEAR_TYPE_LOOKUP_PREFIX)
            .enumerate()
        {
            if matches!(entry.name, EventName::Ordinary(_)) && entry.type_id == type_id {
                return Some(index as u32);
            }
        }
        self.ordinary_by_type.get(&type_id).copied()
    }
}

impl Default for EventRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "std")]
impl core::fmt::Display for EventRegistrationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TypeConflict {
                name,
                existing,
                requested,
            } => write!(
                f,
                "event registration conflict for {name}: existing={existing}, requested={requested}"
            ),
            Self::InvalidCapacity => f.write_str("event retention capacity must be nonzero"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for EventRegistrationError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    struct Damage(#[allow(dead_code)] u32);

    #[derive(Clone, Copy)]
    struct Heal(#[allow(dead_code)] u32);

    #[derive(Clone, Copy)]
    struct Indexed<const N: usize>;

    #[test]
    fn external_source_flag_round_trip() {
        let options = EventOptions::manual().external_source();
        assert!(options.is_external_source());
        assert_eq!(options.retention(), EventRetention::Manual);
    }

    #[test]
    fn default_registry_is_empty() {
        let registry = EventRegistry::default();
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn duplicate_registration_is_idempotent() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        let options = EventOptions::manual();
        let first = registry.register::<Damage>(&owner, options).expect("first");
        let second = registry
            .register::<Damage>(&owner, options)
            .expect("repeat");
        assert_eq!(first, second);
    }

    #[test]
    fn same_name_different_type_is_rejected() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        let name = type_name::<Damage>();
        registry.entries.push(EventEntry {
            name: EventName::Ordinary(name),
            type_id: TypeId::of::<Heal>(),
            options: EventOptions::manual(),
        });
        let err = registry
            .register::<Damage>(&owner, EventOptions::manual())
            .expect_err("conflict");
        assert_eq!(
            err,
            EventRegistrationError::TypeConflict {
                name: name.into(),
                existing: name.into(),
                requested: name.into(),
            }
        );
    }

    #[test]
    fn same_type_conflict_reports_stored_name() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        registry.entries.push(EventEntry {
            name: EventName::Ordinary("stored"),
            type_id: TypeId::of::<Damage>(),
            options: EventOptions::manual(),
        });
        let name = type_name::<Damage>();
        let err = registry
            .register::<Damage>(&owner, EventOptions::manual().external_source())
            .expect_err("conflict");
        assert_eq!(
            err,
            EventRegistrationError::TypeConflict {
                name: name.into(),
                existing: "stored".into(),
                requested: name.into(),
            }
        );
    }

    #[test]
    fn lifecycle_name_scan_requires_exact_rendered_name() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        for kind in [LifecycleKind::Added, LifecycleKind::Removed] {
            for index in [0, 12, usize::MAX] {
                registry
                    .register_lifecycle::<Damage>(&owner, index, kind, EventOptions::manual())
                    .expect("lifecycle");
                assert!(registry.contains_name(&alloc::format!("__lifecycle_{kind:?}_{index}")));
            }
        }
        for name in [
            "__lifecycle_Added_00",
            "__lifecycle_Added_+12",
            "__lifecycle_Removed_",
            "__lifecycle_added_12",
            "__lifecycle_Removed_12x",
        ] {
            assert!(!registry.contains_name(name));
        }
    }

    #[test]
    fn event_id_validate_owner_rejects_foreign_world() {
        let owner_a = WorldOwner::new();
        let owner_b = WorldOwner::new();
        let id = EventId::new(owner_a, 0);
        assert!(registry_owner_check(&id, &owner_b).is_err());
    }

    #[test]
    fn type_id_accessor_returns_registered_type() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        let id = registry
            .register::<Damage>(&owner, EventOptions::manual())
            .expect("register");
        assert_eq!(registry.type_id(&id), Some(TypeId::of::<Damage>()));
    }

    #[test]
    fn ordinary_type_index_ignores_lifecycle_entries_of_the_same_payload_type() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        let lifecycle = registry
            .register_lifecycle::<Damage>(
                &owner,
                0,
                LifecycleKind::Added,
                EventOptions::frame(StageOperation::Update),
            )
            .expect("lifecycle");
        for component_index in 1..LINEAR_TYPE_LOOKUP_PREFIX {
            registry
                .register_lifecycle::<Heal>(
                    &owner,
                    component_index,
                    LifecycleKind::Added,
                    EventOptions::manual(),
                )
                .expect("lifecycle");
        }
        assert!(registry.id_of::<Damage>(&owner).is_none());

        let ordinary = registry
            .register::<Damage>(&owner, EventOptions::manual())
            .expect("ordinary");
        assert_ne!(ordinary, lifecycle);
        assert_eq!(registry.ordinary_by_type.len(), 1);
        assert_eq!(registry.id_of::<Damage>(&owner), Some(ordinary));
    }

    #[test]
    fn adaptive_type_lookup_resolves_prefix_and_tree_entries() {
        let owner = WorldOwner::new();
        let mut registry = EventRegistry::new();
        macro_rules! register {
            ($index:literal) => {
                registry
                    .register::<Indexed<$index>>(&owner, EventOptions::manual())
                    .expect("register");
            };
        }
        register!(0);
        register!(1);
        register!(2);
        register!(3);
        register!(4);
        register!(5);
        register!(6);
        register!(7);
        register!(8);
        register!(9);
        register!(10);
        register!(11);
        register!(12);
        register!(13);
        register!(14);
        register!(15);
        register!(16);

        assert_eq!(registry.len(), 17);
        assert_eq!(registry.ordinary_by_type.len(), 1);

        assert_eq!(
            registry.id_of::<Indexed<0>>(&owner).map(|id| id.index()),
            Some(0)
        );
        assert_eq!(
            registry.id_of::<Indexed<16>>(&owner).map(|id| id.index()),
            Some(16)
        );
        assert_eq!(
            registry
                .register::<Indexed<16>>(&owner, EventOptions::manual())
                .expect("duplicate fallback entry")
                .index(),
            16
        );
    }

    fn registry_owner_check(
        id: &EventId,
        owner: &WorldOwner,
    ) -> Result<(), EventRegistrationError> {
        id.validate_owner(owner)
    }
}
