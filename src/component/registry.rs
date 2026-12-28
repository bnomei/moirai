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
    /// Incompatible layout, ownership, tag options, or lifecycle event policy.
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

/// Component membership and payload storage policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ComponentKind {
    /// Membership in a sparse store.
    Tag,
    /// A value in the table of the entity's archetype.
    Table,
    /// A value in a sparse store.
    Sparse,
}

impl ComponentKind {
    fn of(options: ComponentOptions) -> Self {
        match (options.is_tag(), options.storage()) {
            (true, _) => Self::Tag,
            (false, StorageKind::Table) => Self::Table,
            (false, StorageKind::Sparse) => Self::Sparse,
        }
    }

    fn storage(self) -> StorageKind {
        match self {
            Self::Table => StorageKind::Table,
            Self::Tag | Self::Sparse => StorageKind::Sparse,
        }
    }
}

pub(crate) struct ComponentEntry {
    name: Cow<'static, str>,
    type_id: Option<TypeId>,
    kind: ComponentKind,
    size: usize,
    align: usize,
}

impl ComponentEntry {
    #[inline]
    pub(crate) fn kind(&self) -> ComponentKind {
        self.kind
    }
}

/// Upper bucket bits reserved for the type tag; lower bits hold the registration slot.
const TAG: u32 = 0xffff_0000;
const EMPTY: u32 = u32::MAX;

/// Derives bucket and tag bits from the type ID's hash representation. The bits reach an
/// outlined function in registers, while a [`TypeId`] would pass through memory.
#[inline(always)]
pub(crate) fn type_bits(type_id: TypeId) -> u64 {
    let mut bits = TypeIdBits(0);
    type_id.hash(&mut bits);
    bits.finish()
}

struct TypeIdBits(u64);

impl Hasher for TypeIdBits {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        let mut word = [0; 8];
        for (to, &from) in word.iter_mut().zip(bytes) {
            *to = from;
        }
        self.0 ^= u64::from_ne_bytes(word);
    }
}

/// Maps component or resource types to their original registration slots.
/// Untyped tags keep their slots but have no entry in the hash table.
#[derive(Clone, Default)]
pub(crate) struct TypeDirectory(Box<[u32]>);

impl TypeDirectory {
    /// Builds an index only if `likely` resolves every registered type to its original slot.
    /// Retries with larger tables, falling back to an empty index if none passes validation.
    pub(crate) fn new(len: usize, type_at: &dyn Fn(usize) -> Option<TypeId>) -> Self {
        let typed = |index| type_at(index).map(|type_id| (index, type_id));
        let count = 4 * (0..len).filter_map(typed).count();
        [1, 2, 4]
            .into_iter()
            .map(|more| {
                let count = (more * count).next_power_of_two();
                Self::filled(count, (0..len).filter_map(typed))
            })
            .find(|built| {
                (0..len)
                    .filter_map(typed)
                    .all(|(index, type_id)| built.likely(type_bits(type_id)) == Some(index))
            })
            .unwrap_or_default()
    }

    fn filled(count: usize, types: impl Iterator<Item = (usize, TypeId)>) -> Self {
        let mut buckets = Vec::new();
        if buckets.try_reserve_exact(count).is_ok() {
            buckets.resize(count, EMPTY);
            for (index, type_id) in types {
                let bits = type_bits(type_id);
                let mut bucket = bits as usize & (count - 1);
                while buckets[bucket] != EMPTY {
                    bucket = (bucket + 1) & (count - 1);
                }
                buckets[bucket] = (bits >> 32) as u32 & TAG | u32::from(index as u16);
            }
        }
        Self(buckets.into_boxed_slice())
    }

    /// Returns an unverified slot from the initial bucket.
    /// Callers must check both registry bounds and the full type ID.
    #[inline(always)]
    pub(crate) fn candidate(&self, type_id: TypeId) -> Option<usize> {
        let mask = self.0.len().checked_sub(1)?;
        Some(usize::from(
            self.0[type_bits(type_id) as usize & mask] as u16,
        ))
    }

    /// Returns the original slot for a registered type's [`type_bits`] when the index is
    /// populated. Unregistered types may match another type's tag; callers must establish
    /// registration or validate the result. An empty index returns `None`.
    #[inline(always)]
    pub(crate) fn likely(&self, bits: u64) -> Option<usize> {
        let mask = self.0.len().checked_sub(1)?;
        let mut bucket = bits as usize & mask;
        loop {
            let entry = self.0[bucket];
            let index = entry ^ ((bits >> 32) as u32 & TAG);
            if index < u32::from(u16::MAX) {
                return Some(index as usize);
            }
            if entry == EMPTY {
                return None;
            }
            bucket = (bucket + 1) & mask;
        }
    }

    /// Resolves collisions against the full type ID, or scans a registry without an index.
    /// `type_at` must use the registration order of the registry that built this directory.
    pub(crate) fn search(
        &self,
        type_id: TypeId,
        len: usize,
        type_at: impl Fn(usize) -> Option<TypeId>,
    ) -> Option<usize> {
        let Some(mask) = self.0.len().checked_sub(1) else {
            return (0..len).find(|&index| type_at(index) == Some(type_id));
        };
        let mut bucket = type_bits(type_id) as usize & mask;
        loop {
            let candidate = self.0[bucket];
            if candidate == EMPTY {
                return None;
            }
            let index = usize::from(candidate as u16);
            if type_at(index) == Some(type_id) {
                return Some(index);
            }
            bucket = (bucket + 1) & mask;
        }
    }
}

/// Checked component registration table.
pub(crate) struct ComponentRegistry {
    entries: Vec<ComponentEntry>,
    // Derived only when sealing.
    directory: TypeDirectory,
}

impl ComponentId {
    pub(crate) fn new(owner: WorldOwner, index: u32) -> Self {
        Self { owner, index }
    }

    /// Index within this world's registry. Other worlds can reuse the same index.
    pub fn index(&self) -> usize {
        self.index as usize
    }

    #[inline]
    pub(crate) fn belongs_to(&self, owner: &WorldOwner) -> bool {
        self.owner.same(owner)
    }

    pub(crate) fn validate_owner(&self, owner: &WorldOwner) -> Result<(), RegistrationError> {
        if self.belongs_to(owner) {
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
            directory: TypeDirectory::default(),
        }
    }

    pub(crate) fn seal(mut self) -> Self {
        self.directory = TypeDirectory::new(self.len(), &|index| self.entries[index].type_id);
        self
    }

    /// Leads an unregistered type to the first component, as a shared index entry would.
    #[cfg(test)]
    pub(crate) fn collide_with_first(&mut self, type_id: TypeId) {
        self.directory = TypeDirectory::new(1, &|_| Some(type_id));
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
        self.entries
            .get(id.index())
            .map(|entry| entry.kind.storage())
    }

    #[allow(dead_code)]
    pub fn is_tag(&self, id: &ComponentId) -> Option<bool> {
        self.entries
            .get(id.index())
            .map(|entry| entry.kind == ComponentKind::Tag)
    }

    pub(crate) fn entry_is_tag(&self, index: usize) -> bool {
        self.has_kind(index, ComponentKind::Tag)
    }

    pub(crate) fn entry_is_table(&self, index: usize) -> bool {
        self.has_kind(index, ComponentKind::Table)
    }

    fn has_kind(&self, index: usize, kind: ComponentKind) -> bool {
        self.entries
            .get(index)
            .is_some_and(|entry| entry.kind == kind)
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

    #[inline(never)]
    pub(crate) fn index_of_type(&self, type_id: TypeId) -> Option<usize> {
        self.find_type(type_id).map(|(index, _)| index)
    }

    #[inline]
    pub(crate) fn find_type(&self, type_id: TypeId) -> Option<(usize, &ComponentEntry)> {
        if let Some(index) = self.directory.candidate(type_id) {
            if let Some(entry) = self.entries.get(index) {
                if entry.type_id == Some(type_id) {
                    return Some((index, entry));
                }
            }
        }
        let index = self.search_type(type_id)?;
        Some((index, &self.entries[index]))
    }

    /// Returns the index of a registered type from its [`type_bits`]. An unregistered type may
    /// get the index of another one; callers must check the type of what they find there.
    #[inline(always)]
    pub(crate) fn likely(&self, bits: u64) -> Option<usize> {
        match self.directory.likely(bits) {
            Some(index) => Some(index),
            None => self.scan(bits),
        }
    }

    /// Returns the storage kind at an index from [`Self::likely`], if the type is registered.
    #[inline(always)]
    pub(crate) fn kind_at(&self, index: usize, type_id: TypeId) -> Option<ComponentKind> {
        let entry = &self.entries[index];
        (entry.type_id == Some(type_id)).then_some(entry.kind)
    }

    /// Finds registered types without the directory.
    #[cold]
    #[inline(never)]
    fn scan(&self, bits: u64) -> Option<usize> {
        let matches = |entry: &ComponentEntry| entry.type_id.map(type_bits) == Some(bits);
        self.entries.iter().position(matches)
    }

    #[inline(never)]
    fn search_type(&self, type_id: TypeId) -> Option<usize> {
        self.directory
            .search(type_id, self.len(), |index| self.entries[index].type_id)
    }

    pub(crate) fn entry(&self, index: usize) -> &ComponentEntry {
        &self.entries[index]
    }

    pub(crate) fn directory(&self) -> &TypeDirectory {
        &self.directory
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
            if same_name && same_type && same_layout && entry.kind == ComponentKind::of(options) {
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
                        entry.kind.storage(),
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
        self.directory = TypeDirectory::default();
        self.entries.push(ComponentEntry {
            name: requested.into_stored(),
            type_id,
            kind: ComponentKind::of(options),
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
