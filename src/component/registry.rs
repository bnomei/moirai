//! Checked component registration table for one [`crate::world::World`].
//!
//! Typed and untyped tag registration share conflict detection for names, layouts, and storage
//! policy before dense [`ComponentId`] handles are issued.

use alloc::borrow::Cow;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::any::{type_name, TypeId};
use core::hash::{Hash, Hasher};
use core::mem::{align_of, needs_drop, size_of};

use crate::component::{ComponentOptions, StorageKind};
use crate::hash::FnvHasher;
use crate::world::WorldOwner;

/// Dense registry-local component handle scoped to one world owner.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ComponentId {
    owner: WorldOwner,
    index: u32,
}

/// Component registration conflict or policy violation.
#[non_exhaustive]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegistrationError {
    /// The same `TypeId` was registered with incompatible metadata.
    TypeConflict {
        /// Registration name associated with the conflict.
        name: String,
        /// Existing entry name.
        existing: String,
        /// Requested entry name.
        requested: String,
    },
    /// The registration name is already bound to different metadata.
    NameConflict {
        /// Registration name associated with the conflict.
        name: String,
        /// Existing entry name.
        existing: String,
        /// Requested entry name.
        requested: String,
    },
    /// Size, alignment, or owner metadata does not match an existing entry.
    LayoutConflict {
        /// Registration name associated with the conflict.
        name: String,
        /// Human-readable layout detail.
        detail: String,
    },
    /// Typed tag registration violated zero-sized non-dropping requirements.
    InvalidTag {
        /// Registration name associated with the conflict.
        name: String,
        /// Human-readable validation detail.
        detail: String,
    },
    /// Requested storage policy is incompatible with the component shape.
    UnsupportedStorage {
        /// Registration name associated with the conflict.
        name: String,
        /// Human-readable policy detail.
        detail: String,
    },
}

enum RequestedName<'a> {
    Default(&'static str),
    Caller(&'a str),
}

impl<'a> From<&'a str> for RequestedName<'a> {
    fn from(name: &'a str) -> Self {
        Self::Caller(name)
    }
}

impl RequestedName<'_> {
    fn as_str(&self) -> &str {
        match self {
            Self::Default(s) => s,
            Self::Caller(s) => s,
        }
    }

    fn into_stored(self) -> Cow<'static, str> {
        match self {
            Self::Default(s) => Cow::Borrowed(s),
            Self::Caller(s) => Cow::Owned(s.to_string()),
        }
    }
}

struct ComponentEntry {
    name: Cow<'static, str>,
    type_id: Option<TypeId>,
    is_tag: bool,
    storage: StorageKind,
    size: usize,
    align: usize,
}

const MIN_INDEXED_ENTRIES: usize = 16;
const EMPTY: u32 = u32::MAX;

#[inline]
fn type_bucket(type_id: TypeId, mask: usize) -> usize {
    let mut hash = FnvHasher::new();
    type_id.hash(&mut hash);
    hash.finish() as usize & mask
}

/// Checked component registration table.
pub(crate) struct ComponentRegistry {
    entries: Vec<ComponentEntry>,
    // Derived only when sealing a wide registry. Empty means use the dense scan.
    type_slots: Box<[u32]>,
}

impl ComponentId {
    pub(crate) fn new(owner: WorldOwner, index: u32) -> Self {
        Self { owner, index }
    }

    /// Dense registry index for diagnostics and lifecycle event wiring.
    pub fn index(&self) -> usize {
        self.index as usize
    }

    pub(crate) fn validate_owner(&self, owner: &WorldOwner) -> Result<(), RegistrationError> {
        if self.owner.same(owner) {
            Ok(())
        } else {
            Err(RegistrationError::LayoutConflict {
                name: String::from("<component>"),
                detail: String::from("component id belongs to a different world"),
            })
        }
    }
}

impl ComponentRegistry {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            type_slots: Box::default(),
        }
    }

    pub(crate) fn seal(mut self) -> Self {
        if self.len() < MIN_INDEXED_ENTRIES || self.len() > u32::MAX as usize {
            return self;
        }
        let typed = self.entries.iter().filter(|e| e.type_id.is_some()).count();
        // The entry allocation already holds many words per component, so this
        // count fits in usize. Leave at least one empty bucket to terminate misses.
        let count = (typed + typed.div_ceil(2)).next_power_of_two();
        let mut slots = Vec::new();
        if typed != 0 && slots.try_reserve_exact(count).is_ok() {
            slots.resize(count, EMPTY);
            let mask = count - 1;
            for (ordinal, entry) in self.entries.iter().enumerate() {
                if let Some(type_id) = entry.type_id {
                    let mut bucket = type_bucket(type_id, mask);
                    while slots[bucket] != EMPTY {
                        bucket = (bucket + 1) & mask;
                    }
                    slots[bucket] = ordinal as u32;
                }
            }
        }
        self.type_slots = slots.into_boxed_slice();
        self
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn register_typed<T: 'static>(
        &mut self,
        owner: &WorldOwner,
        name: Option<&str>,
        options: ComponentOptions,
    ) -> Result<ComponentId, RegistrationError> {
        let name = match name {
            Some(name) => RequestedName::Caller(name),
            None => RequestedName::Default(type_name::<T>()),
        };
        if options.is_tag() {
            Self::validate_typed_tag::<T>(name.as_str())?;
        }
        if options.storage() == StorageKind::Table && options.is_tag() {
            return Err(RegistrationError::UnsupportedStorage {
                name: name.as_str().to_string(),
                detail: String::from("tag components cannot use table storage"),
            });
        }
        self.register_inner(
            owner,
            name,
            Some(TypeId::of::<T>()),
            options,
            size_of::<T>(),
            align_of::<T>(),
        )
    }

    pub fn register_untyped(
        &mut self,
        owner: &WorldOwner,
        name: &str,
        options: ComponentOptions,
    ) -> Result<ComponentId, RegistrationError> {
        if !options.is_tag() {
            return Err(RegistrationError::LayoutConflict {
                name: name.to_string(),
                detail: String::from("untyped registration requires tag options"),
            });
        }
        if options.storage() == StorageKind::Table {
            return Err(RegistrationError::UnsupportedStorage {
                name: name.to_string(),
                detail: String::from("untyped tags cannot use table storage"),
            });
        }
        self.register_inner(owner, name, None, options, 0, 1)
    }

    pub fn storage_kind(&self, id: &ComponentId) -> Option<StorageKind> {
        self.entries.get(id.index()).map(|entry| entry.storage)
    }

    #[allow(dead_code)]
    pub fn is_tag(&self, id: &ComponentId) -> Option<bool> {
        self.entries.get(id.index()).map(|entry| entry.is_tag)
    }

    pub(crate) fn entry_is_tag(&self, index: usize) -> bool {
        self.entries.get(index).is_some_and(|entry| entry.is_tag)
    }

    pub(crate) fn entry_is_table(&self, index: usize) -> bool {
        self.entries
            .get(index)
            .is_some_and(|entry| entry.storage == StorageKind::Table)
    }

    pub(crate) fn component_name(&self, id: &ComponentId) -> String {
        self.entries
            .get(id.index())
            .map(|entry| entry.name.as_ref().to_string())
            .unwrap_or_else(|| String::from("<unknown component>"))
    }

    pub(crate) fn type_id_for_index(&self, index: usize) -> Option<TypeId> {
        self.entries.get(index).and_then(|entry| entry.type_id)
    }

    #[inline]
    pub(crate) fn index_of_type(&self, type_id: TypeId) -> Option<usize> {
        if self.type_slots.is_empty() {
            return self
                .entries
                .iter()
                .position(|entry| entry.type_id == Some(type_id));
        }
        let mask = self.type_slots.len() - 1;
        let mut bucket = type_bucket(type_id, mask);
        loop {
            let candidate = self.type_slots[bucket];
            if candidate == EMPTY {
                return None;
            }
            let index = candidate as usize;
            if self.entries[index].type_id == Some(type_id) {
                return Some(index);
            }
            bucket = (bucket + 1) & mask;
        }
    }

    pub(crate) fn id_of<T: 'static>(&self, owner: &WorldOwner) -> Option<ComponentId> {
        self.index_of_type(TypeId::of::<T>())
            .map(|index| ComponentId::new(owner.clone(), index as u32))
    }

    fn register_inner<'a>(
        &mut self,
        owner: &WorldOwner,
        requested: impl Into<RequestedName<'a>>,
        type_id: Option<TypeId>,
        options: ComponentOptions,
        size: usize,
        align: usize,
    ) -> Result<ComponentId, RegistrationError> {
        let requested = requested.into();
        let name = requested.as_str();
        // Names and typed IDs are unique, so an exact repeat cannot follow a conflict.
        for (index, entry) in self.entries.iter().enumerate() {
            let same_name = entry.name == name;
            let same_type = entry.type_id == type_id;
            let same_typed_id = type_id.is_some() && same_type;
            if !same_name && !same_typed_id {
                continue;
            }
            let same_layout = entry.size == size && entry.align == align;
            if same_name
                && same_type
                && same_layout
                && entry.is_tag == options.is_tag()
                && entry.storage == options.storage()
            {
                return Ok(ComponentId::new(owner.clone(), index as u32));
            }
            return Err(if !same_typed_id {
                RegistrationError::NameConflict {
                    name: name.to_string(),
                    existing: entry.name.as_ref().to_string(),
                    requested: name.to_string(),
                }
            } else if !same_layout {
                RegistrationError::LayoutConflict {
                    name: name.to_string(),
                    detail: format!(
                        "existing={}:{}x{} {:?} {:?}; requested={}:{}x{} {:?} {:?}",
                        entry.name,
                        entry.size,
                        entry.align,
                        entry.type_id,
                        entry.storage,
                        name,
                        size,
                        align,
                        type_id,
                        options.storage()
                    ),
                }
            } else {
                RegistrationError::TypeConflict {
                    name: name.to_string(),
                    existing: entry.name.as_ref().to_string(),
                    requested: name.to_string(),
                }
            });
        }

        let index = self.entries.len() as u32;
        // Normally only the builder registers. Never leave a stale directory on append.
        self.type_slots = Box::default();
        self.entries.push(ComponentEntry {
            name: requested.into_stored(),
            type_id,
            is_tag: options.is_tag(),
            storage: options.storage(),
            size,
            align,
        });
        Ok(ComponentId::new(owner.clone(), index))
    }

    fn validate_typed_tag<T: 'static>(name: &str) -> Result<(), RegistrationError> {
        if size_of::<T>() != 0 || needs_drop::<T>() {
            return Err(RegistrationError::InvalidTag {
                name: name.to_string(),
                detail: String::from("typed tag components must be zero-sized and non-dropping"),
            });
        }
        Ok(())
    }
}

impl Default for ComponentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "std")]
impl core::fmt::Display for RegistrationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TypeConflict {
                name,
                existing,
                requested,
            } => write!(
                f,
                "component type conflict for {name}: existing={existing}, requested={requested}"
            ),
            Self::NameConflict {
                name,
                existing,
                requested,
            } => write!(
                f,
                "component name conflict for {name}: existing={existing}, requested={requested}"
            ),
            Self::LayoutConflict { name, detail } => {
                write!(f, "component layout conflict for {name}: {detail}")
            }
            Self::InvalidTag { name, detail } => {
                write!(f, "invalid tag component {name}: {detail}")
            }
            Self::UnsupportedStorage { name, detail } => {
                write!(f, "unsupported storage for {name}: {detail}")
            }
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for RegistrationError {}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod default_tests {
    use super::ComponentRegistry;

    #[test]
    fn default_registry_is_empty() {
        assert_eq!(ComponentRegistry::default().len(), 0);
    }
}
