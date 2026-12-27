//! Typed resource table with added/changed ticks, borrow locks, and scoped take/restore.
//!
//! Registration assigns stable slots that schedule conditions can reuse. Removing
//! a value or lending it to a scope leaves its slot and type mapping intact.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::any::type_name;
use core::any::{Any, TypeId};

use crate::component::TypeDirectory;
use crate::time::ChangeTick;
use crate::world::WorldError;

#[allow(dead_code)]
pub(crate) struct ResourceStore {
    slots: Slots,
    entries: Vec<Option<ResourceEntry>>,
    locked: Vec<TypeId>,
}

/// Which slot each type has. Kept apart from the entries, so that finding out why one is vacant
/// needs no borrow of them.
struct Slots {
    types: Vec<TypeId>,
    names: Vec<&'static str>,
    directory: TypeDirectory,
    scoped: Option<usize>,
}

impl Slots {
    /// Kept out of line, so that typed accessors share the machine code on targets with
    /// limited flash.
    #[inline(never)]
    fn index_of(&self, type_id: TypeId) -> Option<usize> {
        match self.directory.candidate(type_id) {
            Some(index) if self.types.get(index) == Some(&type_id) => Some(index),
            _ => self.search(type_id),
        }
    }

    /// The slot of a registered type. An unregistered type can get the slot of another.
    #[inline(always)]
    fn likely(&self, type_id: TypeId) -> Option<usize> {
        match self.directory.likely(type_id) {
            Some(index) => Some(index),
            None => self.search(type_id),
        }
    }

    #[inline(never)]
    fn search(&self, type_id: TypeId) -> Option<usize> {
        self.directory
            .search(type_id, self.types.len(), |index| Some(self.types[index]))
    }

    /// Why a type has no value to change: `Ok` if its slot is vacant.
    #[cold]
    #[inline(never)]
    fn refuse(&self, poisoned: bool, type_id: TypeId, name: &str) -> Result<(), WorldError> {
        if poisoned {
            return Err(WorldError::ChangeTickExhausted);
        }
        self.absent(type_id, name)
    }

    /// Why a type has no value: `Ok` if its slot is vacant.
    #[inline(never)]
    fn absent(&self, type_id: TypeId, name: &str) -> Result<(), WorldError> {
        match self.index_of(type_id) {
            Some(index) if self.scoped != Some(index) => Ok(()),
            found => Err(inaccessible(found.is_some(), name)),
        }
    }
}

pub(crate) struct ScopedResource<R> {
    value: Box<dyn Any>,
    added: ChangeTick,
    changed: ChangeTick,
    marker: core::marker::PhantomData<fn() -> R>,
}

impl<R: 'static> ScopedResource<R> {
    pub(crate) fn get(&self) -> &R {
        self.value
            .downcast_ref::<R>()
            .expect("scoped resource type matches registration")
    }

    pub(crate) fn get_mut(&mut self) -> &mut R {
        self.value
            .downcast_mut::<R>()
            .expect("scoped resource type matches registration")
    }
}

struct ResourceEntry {
    value: Box<dyn Any>,
    added: ChangeTick,
    changed: ChangeTick,
}

impl ResourceEntry {
    fn get<R: 'static>(&self) -> &R {
        self.value.downcast_ref().expect("resource type match")
    }
}

impl ResourceStore {
    pub fn new() -> Self {
        Self {
            slots: Slots {
                types: Vec::new(),
                names: Vec::new(),
                directory: TypeDirectory::default(),
                scoped: None,
            },
            entries: Vec::new(),
            locked: Vec::new(),
        }
    }

    pub fn register<R: 'static>(&mut self) -> usize {
        self.register_type(TypeId::of::<R>(), type_name::<R>())
    }

    fn register_type(&mut self, type_id: TypeId, name: &'static str) -> usize {
        let slots = &mut self.slots;
        if let Some(index) = slots.types.iter().position(|id| *id == type_id) {
            return index;
        }
        let index = slots.types.len();
        // Normally only the builder registers. Never leave a stale directory on append.
        slots.directory = TypeDirectory::default();
        slots.types.push(type_id);
        slots.names.push(name);
        self.entries.push(None);
        index
    }

    /// Builds the optional type index after registration and before seeding values.
    pub fn seal(mut self) -> Self {
        let types = &self.slots.types;
        self.slots.directory = TypeDirectory::new(types.len(), &|index| Some(types[index]));
        self
    }

    pub fn register_state<S: Eq + 'static>(&mut self) {
        self.register::<crate::state::State<S>>();
    }

    pub fn contains<R: 'static>(&self) -> bool {
        self.contains_type(TypeId::of::<R>())
    }

    pub(crate) fn contains_type(&self, type_id: TypeId) -> bool {
        self.entry_for(type_id).is_some()
    }

    /// A vacant slot is accessible, but a scoped slot belongs to the callback
    /// until its guard restores the value or cancels the scope.
    pub fn accessible_index<R: 'static>(&self) -> Result<usize, WorldError> {
        match self.index_of(TypeId::of::<R>()) {
            Some(index) if self.slots.scoped != Some(index) => Ok(index),
            found => Err(inaccessible(found.is_some(), type_name::<R>())),
        }
    }

    pub fn is_present_at(&self, index: usize) -> bool {
        self.entries[index].is_some()
    }

    pub fn scope_index<R: 'static>(&self) -> Result<usize, WorldError> {
        if self.slots.scoped.is_some() {
            return Err(inaccessible(true, type_name::<R>()));
        }
        self.accessible_index::<R>()
    }

    pub fn take_for_scope_at<R: 'static>(&mut self, index: usize) -> Option<ScopedResource<R>> {
        self.slots.scoped = Some(index);
        self.entries[index].take().map(|entry| {
            debug_assert!(entry.value.is::<R>());
            ScopedResource {
                value: entry.value,
                added: entry.added,
                changed: entry.changed,
                marker: core::marker::PhantomData,
            }
        })
    }

    pub fn restore_scope<R: 'static>(
        &mut self,
        resource: ScopedResource<R>,
        changed: Option<ChangeTick>,
    ) -> Result<(), WorldError> {
        // The callback may have swapped worlds, including two worlds scoping R
        // at different slots. Validate and use the current store's active slot.
        let index = self
            .slots
            .scoped
            .filter(|&slot| self.slots.types[slot] == TypeId::of::<R>())
            .ok_or_else(|| WorldError::ResourceScoped {
                name: String::from(type_name::<R>()),
            })?;
        self.entries[index] = Some(ResourceEntry {
            value: resource.value,
            added: resource.added,
            changed: changed.unwrap_or(resource.changed),
        });
        self.slots.scoped = None;
        Ok(())
    }

    pub(crate) fn seed_vacant_at(&mut self, index: usize, value: Box<dyn Any>, tick: ChangeTick) {
        debug_assert_eq!(value.as_ref().type_id(), self.slots.types[index]);
        let slot = &mut self.entries[index];
        debug_assert!(slot.is_none());
        *slot = Some(ResourceEntry {
            value,
            added: tick,
            changed: tick,
        });
    }

    pub fn insert_at<R: 'static>(&mut self, index: usize, value: R, tick: ChangeTick) -> Option<R> {
        let slot = &mut self.entries[index];
        if let Some(entry) = slot.as_mut() {
            let stored = entry
                .value
                .downcast_mut::<R>()
                .expect("resource type matches registration");
            let previous = core::mem::replace(stored, value);
            entry.changed = tick;
            return Some(previous);
        }
        *slot = Some(ResourceEntry {
            value: Box::new(value),
            added: tick,
            changed: tick,
        });
        None
    }

    pub fn remove<R: 'static>(&mut self) -> Result<Option<R>, WorldError> {
        // A lease locks only resources that are present, so a locked type is always registered.
        let index = self.accessible_index::<R>()?;
        if self.is_locked::<R>() {
            return Err(WorldError::ResourceInUse {
                name: String::from(type_name::<R>()),
            });
        }
        Ok(self.entries[index].take().map(|entry| {
            *entry
                .value
                .downcast::<R>()
                .expect("resource type matches registration")
        }))
    }

    pub fn get<R: 'static>(&self) -> Result<Option<&R>, WorldError> {
        let type_id = TypeId::of::<R>();
        // The downcast proves the type, so finding the slot leaves that comparison out.
        if let Some(entry) = self.likely(type_id) {
            if let Some(value) = entry.value.downcast_ref() {
                return Ok(Some(value));
            }
        }
        self.slots.absent(type_id, type_name::<R>()).map(|()| None)
    }

    /// The value, marked changed at the next tick. Running out of ticks poisons the world.
    pub fn get_mut<R: 'static>(
        &mut self,
        last: &mut ChangeTick,
        poisoned: &mut bool,
    ) -> Result<Option<&mut R>, WorldError> {
        let type_id = TypeId::of::<R>();
        if !*poisoned {
            if let Some(entry) = likely_mut(&self.slots, &mut self.entries, type_id) {
                if let Some(value) = entry.value.downcast_mut() {
                    if let Ok(tick) = last.issue() {
                        entry.changed = tick;
                        return Ok(Some(value));
                    }
                    *poisoned = true;
                }
            }
        }
        // One call for every refusal keeps typed callers small.
        self.slots
            .refuse(*poisoned, type_id, type_name::<R>())
            .map(|()| None)
    }

    /// The present entry of a registered type. An unregistered type can get the entry of another.
    #[inline(never)]
    fn likely(&self, type_id: TypeId) -> Option<&ResourceEntry> {
        self.entries[self.slots.likely(type_id)?].as_ref()
    }

    #[cfg(test)]
    pub fn get_optional<R: 'static>(&self) -> Option<&R> {
        self.entry_for(TypeId::of::<R>())
            .map(ResourceEntry::get::<R>)
    }

    pub fn get_optional_at<R: 'static>(&self, slot: usize) -> Option<&R> {
        // The caller resolved R in this registry. Scoped and vacant entries are None.
        self.entries[slot].as_ref().map(ResourceEntry::get::<R>)
    }

    pub fn added_tick<R: 'static>(&self) -> Result<Option<ChangeTick>, WorldError> {
        let index = self.accessible_index::<R>()?;
        Ok(self.entries[index].as_ref().map(|entry| entry.added))
    }

    pub fn changed_tick<R: 'static>(&self) -> Result<Option<ChangeTick>, WorldError> {
        let index = self.accessible_index::<R>()?;
        Ok(self.entries[index].as_ref().map(|entry| entry.changed))
    }

    pub(crate) fn install_lease_locks(&mut self, required_resources: Vec<TypeId>) {
        self.locked = required_resources;
    }

    pub(crate) fn release_lease_locks(&mut self) {
        self.locked = Vec::new();
    }

    pub fn type_name(&self, type_id: TypeId) -> Option<&str> {
        let slot = self.slots.types.iter().position(|id| *id == type_id)?;
        Some(self.slots.names[slot])
    }

    pub fn ticks_at(&self, slot: usize) -> Option<(ChangeTick, ChangeTick)> {
        self.entries[slot].as_ref().map(|e| (e.added, e.changed))
    }

    pub fn cancel_scope(&mut self) {
        self.slots.scoped = None;
    }

    fn entry_for(&self, type_id: TypeId) -> Option<&ResourceEntry> {
        // A scoped resource's entry is taken until its guard restores it.
        self.entries[self.index_of(type_id)?].as_ref()
    }

    pub fn index_of(&self, type_id: TypeId) -> Option<usize> {
        self.slots.index_of(type_id)
    }

    fn is_locked<R: 'static>(&self) -> bool {
        let type_id = TypeId::of::<R>();
        self.locked.contains(&type_id)
    }
}

/// [`ResourceStore::likely`] for writing. Leaves the slots free for a caller that finds nothing.
#[inline(never)]
fn likely_mut<'a>(
    slots: &Slots,
    entries: &'a mut [Option<ResourceEntry>],
    type_id: TypeId,
) -> Option<&'a mut ResourceEntry> {
    entries[slots.likely(type_id)?].as_mut()
}

// Keep error construction and type-name allocation out of generic accessors.
#[cold]
#[inline(never)]
fn inaccessible(registered: bool, name: &str) -> WorldError {
    let name = String::from(name);
    if registered {
        WorldError::ResourceScoped { name }
    } else {
        WorldError::UnregisteredResource { name }
    }
}

impl Default for ResourceStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::ChangeTick;

    #[derive(Debug, PartialEq)]
    struct Score(i32);

    #[derive(Debug, PartialEq)]
    struct Other(i32);

    #[test]
    fn lease_locks_block_removal_until_released() {
        let mut store = ResourceStore::new();
        let index = store.register::<Score>();
        let tick = ChangeTick::from_raw(1);
        assert!(store.insert_at(index, Score(1), tick).is_none());
        store.install_lease_locks(alloc::vec![TypeId::of::<Score>()]);
        assert!(matches!(
            store.remove::<Score>(),
            Err(WorldError::ResourceInUse { .. })
        ));
        store.release_lease_locks();
        assert_eq!(store.remove::<Score>().expect("remove"), Some(Score(1)));
    }

    #[test]
    fn tick_helpers_and_default_constructor() {
        let mut default_store = ResourceStore::default();
        let index = default_store.register::<Score>();
        let tick = ChangeTick::from_raw(3);
        assert!(default_store.insert_at(index, Score(9), tick).is_none());
        assert_eq!(
            default_store.added_tick::<Score>().expect("added"),
            Some(tick)
        );
        assert_eq!(
            default_store.changed_tick::<Score>().expect("changed"),
            Some(tick)
        );
        let type_id = TypeId::of::<Score>();
        assert_eq!(default_store.get_optional::<Score>(), Some(&Score(9)));
        assert_eq!(default_store.ticks_at(index), Some((tick, tick)));
        assert!(default_store
            .type_name(type_id)
            .is_some_and(|name| name.ends_with("Score")));
    }

    #[test]
    fn duplicate_register_returns_existing_index() {
        let mut store = ResourceStore::new();
        let first = store.register::<Score>();
        let second = store.register::<Score>();
        assert_eq!(first, second);
    }

    #[test]
    fn scope_restore_and_tick_for_error_paths() {
        let mut store = ResourceStore::new();
        let index = store.register::<Score>();
        let tick = ChangeTick::from_raw(1);
        assert!(store.insert_at(index, Score(1), tick).is_none());
        let index = store.scope_index::<Score>().expect("scope");
        let _ = store.take_for_scope_at::<Score>(index);
        assert!(matches!(
            store.scope_index::<Score>(),
            Err(WorldError::ResourceScoped { .. })
        ));
        assert!(matches!(
            store.scope_index::<Other>(),
            Err(WorldError::ResourceScoped { .. })
        ));
        assert!(matches!(
            store.accessible_index::<Score>(),
            Err(WorldError::ResourceScoped { .. })
        ));
        assert!(store.get_optional::<Score>().is_none());
        assert!(store.ticks_at(index).is_none());
        store.cancel_scope();

        let mut other = ResourceStore::new();
        other.register::<Score>();
        let index = other.register::<Other>();
        let _ = other.take_for_scope_at::<Other>(index);
        assert!(matches!(
            other.restore_scope(
                ScopedResource::<Score> {
                    value: Box::new(Score(2)),
                    added: tick,
                    changed: tick,
                    marker: core::marker::PhantomData,
                },
                None,
            ),
            Err(WorldError::ResourceScoped { .. })
        ));

        let mut store = ResourceStore::new();
        let index = store.register::<Score>();
        assert!(!store.is_present_at(index));
        assert!(store.get_optional::<Score>().is_none());
        assert!(store.get_optional::<i32>().is_none());
        for id in [TypeId::of::<Score>(), TypeId::of::<i32>()] {
            assert!(store.index_of(id).and_then(|i| store.ticks_at(i)).is_none());
        }
        assert!(matches!(
            store.changed_tick::<i32>(),
            Err(WorldError::UnregisteredResource { .. })
        ));
    }
}
