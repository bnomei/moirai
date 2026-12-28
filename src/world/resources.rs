//! World-scoped resource and state storage.
//!
//! Resource inserts and mutable borrows issue change ticks. [`World::resource_scope_mut`]
//! and [`World::resource_scope_ref`] temporarily remove a resource while running a
//! closure against the rest of the world.

use crate::resource::ScopedResource;
use crate::time::ChangeTick;
use crate::world::{World, WorldError};

struct ResourceScopeGuard<'world, R: 'static> {
    world: &'world mut World,
    resource: Option<ScopedResource<R>>,
    changed: Option<ChangeTick>,
    active: bool,
}

impl<'world, R: 'static> ResourceScopeGuard<'world, R> {
    fn new(
        world: &'world mut World,
        resource: Option<ScopedResource<R>>,
        changed: Option<ChangeTick>,
    ) -> Self {
        Self {
            world,
            resource,
            changed,
            active: true,
        }
    }

    fn call_mut<T>(&mut self, f: impl FnOnce(Option<&mut R>, &mut World) -> T) -> T {
        f(
            self.resource.as_mut().map(ScopedResource::get_mut),
            self.world,
        )
    }

    fn call_ref<T>(&mut self, f: impl FnOnce(Option<&R>, &mut World) -> T) -> T {
        f(self.resource.as_ref().map(ScopedResource::get), self.world)
    }

    // Both return paths forget the guard after restoration. Even on error, it must
    // release the scope and retain no owned value that still needs to be dropped.
    fn restore(&mut self) -> Result<(), WorldError> {
        if !self.active {
            return Ok(());
        }
        self.active = false;

        let result = if let Some(resource) = self.resource.take() {
            self.world
                .resources
                .restore_scope::<R>(resource, self.changed)
        } else {
            self.world.resources.cancel_scope();
            Ok(())
        };
        if result.is_err() {
            self.world.resources.cancel_scope();
        }
        result
    }
}

impl<R: 'static> Drop for ResourceScopeGuard<'_, R> {
    fn drop(&mut self) {
        // The callback can replace the world. Don't panic on a restore error
        // while unwinding; the normal return path reports the error explicitly.
        let _ = self.restore();
    }
}

impl World {
    /// Whether resource `R` is registered and currently stored.
    pub fn contains_resource<R: 'static>(&self) -> bool {
        self.resources.contains::<R>()
    }

    /// Insert or replace resource `R`, returning any previous value.
    pub fn insert_resource<R: 'static>(&mut self, value: R) -> Result<Option<R>, WorldError> {
        self.ensure_mutable()?;
        let index = self.resources.accessible_index::<R>()?;
        let tick = self.issue_change_tick()?;
        Ok(self.resources.insert_at(index, value, tick))
    }

    /// Remove resource `R` when it is not locked or scoped.
    pub fn remove_resource<R: 'static>(&mut self) -> Result<Option<R>, WorldError> {
        self.ensure_mutable()?;
        self.resources.remove::<R>()
    }

    /// Immutable access to resource `R`.
    #[inline]
    pub fn resource<R: 'static>(&self) -> Result<Option<&R>, WorldError> {
        self.resources.get::<R>()
    }

    /// Mutable access to resource `R`, issuing a change tick when present.
    #[inline]
    pub fn resource_mut<R: 'static>(&mut self) -> Result<Option<&mut R>, WorldError> {
        self.resources
            .get_mut(&mut self.change_tick, &mut self.mutation_poisoned)
    }

    /// Change tick recorded when resource `R` was last inserted.
    pub fn resource_added_tick<R: 'static>(&self) -> Result<Option<ChangeTick>, WorldError> {
        self.resources.added_tick::<R>()
    }

    /// Change tick recorded when resource `R` was last mutated.
    pub fn resource_changed_tick<R: 'static>(&self) -> Result<Option<ChangeTick>, WorldError> {
        self.resources.changed_tick::<R>()
    }

    /// Temporarily remove resource `R`, run `f` with mutable access, then restore it.
    pub fn resource_scope_mut<R: 'static, T>(
        &mut self,
        f: impl FnOnce(Option<&mut R>, &mut World) -> T,
    ) -> Result<T, WorldError> {
        self.ensure_mutable()?;
        let index = self.resources.scope_index::<R>()?;
        let changed = if self.resources.is_present_at(index) {
            Some(self.issue_change_tick()?)
        } else {
            None
        };
        let taken = self.resources.take_for_scope_at::<R>(index);
        let mut guard = ResourceScopeGuard::new(self, taken, changed);
        let result = guard.call_mut(f);
        let restored = guard.restore();
        core::mem::forget(guard);
        restored.map(|()| result)
    }

    /// Temporarily remove resource `R`, run `f` with shared access, then restore it.
    pub fn resource_scope_ref<R: 'static, T>(
        &mut self,
        f: impl FnOnce(Option<&R>, &mut World) -> T,
    ) -> Result<T, WorldError> {
        self.ensure_mutable()?;
        let index = self.resources.scope_index::<R>()?;
        let taken = self.resources.take_for_scope_at::<R>(index);
        let mut guard = ResourceScopeGuard::new(self, taken, None);
        let result = guard.call_ref(f);
        let restored = guard.restore();
        core::mem::forget(guard);
        restored.map(|()| result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::WorldBuilder;

    struct Primary;
    struct Other;

    #[test]
    fn restore_failure_cancels_the_scope_sentinel() {
        let mut builder = WorldBuilder::new();
        builder.insert_resource(Primary);
        builder.insert_resource(Other);
        let mut world = builder.build().expect("world");
        let index = world
            .resources
            .scope_index::<Primary>()
            .expect("primary slot");
        let primary = world.resources.take_for_scope_at::<Primary>(index);
        let mut guard = ResourceScopeGuard::new(&mut world, primary, None);

        guard.world.resources.cancel_scope();
        let store = &mut guard.world.resources;
        let index = store.scope_index::<Other>().expect("other slot");
        let other = store.take_for_scope_at::<Other>(index);
        assert!(guard.restore().is_err());
        let store = &guard.world.resources;
        let index = store
            .scope_index::<Other>()
            .expect("scope sentinel cleared");
        assert!(!store.is_present_at(index));
        drop(other);
    }

    #[test]
    fn resource_mut_stays_refused_once_ticks_ran_out() {
        let mut builder = WorldBuilder::new();
        builder.insert_resource(Primary);
        let mut world = builder.build().expect("world");
        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX));
        for _ in 0..2 {
            assert!(matches!(
                world.resource_mut::<Primary>(),
                Err(WorldError::ChangeTickExhausted)
            ));
        }
    }
}
