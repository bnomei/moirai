//! Boxed trait objects that give their concrete type back.
//!
//! A safe downcast asks the value for its type through a virtual call. The
//! `unsafe-downcast` feature keeps the type ID beside the box instead, which leaves an inline
//! comparison and a pointer cast. Both refuse every other type, so callers cannot tell them
//! apart. No other module may contain unsafe code, and without the feature neither may this one.

use alloc::boxed::Box;
use core::any::Any;
#[cfg(feature = "unsafe-downcast")]
use core::any::TypeId;
use core::ops::{Deref, DerefMut};

use crate::storage::{ErasedSparseStorage, ErasedTableColumn};

/// Views a trait object as [`Any`]. An implementation must return the object itself.
pub(crate) trait Upcast {
    fn upcast(&self) -> &dyn Any;
    fn upcast_mut(&mut self) -> &mut dyn Any;
}

macro_rules! upcast {
    ($($object:ty),+) => {$(
        impl Upcast for $object {
            #[inline(always)]
            fn upcast(&self) -> &dyn Any {
                self
            }

            #[inline(always)]
            fn upcast_mut(&mut self) -> &mut dyn Any {
                self
            }
        }
    )+};
}

upcast!(dyn Any, dyn ErasedSparseStorage, dyn ErasedTableColumn);

/// A boxed trait object `D` that can be downcast to the type it was created from.
pub(crate) struct Erased<D: ?Sized> {
    #[cfg(feature = "unsafe-downcast")]
    type_id: TypeId,
    value: Box<D>,
}

impl<D: ?Sized + Upcast> Erased<D> {
    pub(crate) fn new(value: Box<D>) -> Self {
        Self {
            #[cfg(feature = "unsafe-downcast")]
            type_id: value.upcast().type_id(),
            value,
        }
    }

    pub(crate) fn into_box(self) -> Box<D> {
        self.value
    }

    #[cfg(not(feature = "unsafe-downcast"))]
    #[inline(always)]
    pub(crate) fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        self.value.upcast().downcast_ref()
    }

    #[cfg(not(feature = "unsafe-downcast"))]
    #[inline(always)]
    pub(crate) fn downcast_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.value.upcast_mut().downcast_mut()
    }

    #[cfg(feature = "unsafe-downcast")]
    #[inline(always)]
    pub(crate) fn downcast_ref<T: 'static>(&self) -> Option<&T> {
        if self.type_id != TypeId::of::<T>() {
            return None;
        }
        debug_assert!(self.value.upcast().is::<T>());
        let value: *const D = &*self.value;
        // SAFETY: `new` read the ID from this value, and a box cannot exchange its unsized
        // value for one of another type, so the value is a `T`. The pointer comes from a
        // shared borrow that lasts as long as the returned reference.
        Some(unsafe { &*value.cast() })
    }

    #[cfg(feature = "unsafe-downcast")]
    #[inline(always)]
    pub(crate) fn downcast_mut<T: 'static>(&mut self) -> Option<&mut T> {
        if self.type_id != TypeId::of::<T>() {
            return None;
        }
        debug_assert!(self.value.upcast_mut().is::<T>());
        let value: *mut D = &mut *self.value;
        // SAFETY: as in `downcast_ref`, from an exclusive borrow.
        Some(unsafe { &mut *value.cast() })
    }
}

impl<D: ?Sized> Deref for Erased<D> {
    type Target = D;

    #[inline(always)]
    fn deref(&self) -> &D {
        &self.value
    }
}

impl<D: ?Sized> DerefMut for Erased<D> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut D {
        &mut self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::rc::Rc;

    fn erase<T: 'static>(value: T) -> Erased<dyn Any> {
        Erased::new(Box::new(value))
    }

    #[test]
    fn a_value_comes_back_only_as_the_type_it_was_boxed_as() {
        #[derive(Debug, PartialEq)]
        struct Meters(u32);
        #[derive(Debug, PartialEq)]
        struct Feet(u32);

        let mut value = erase(Meters(3));
        assert_eq!(value.downcast_ref::<Feet>(), None);
        assert_eq!(value.downcast_mut::<Feet>(), None);
        assert_eq!(value.downcast_ref::<Box<Meters>>(), None);
        value.downcast_mut::<Meters>().unwrap().0 += 4;
        assert_eq!(value.downcast_ref(), Some(&Meters(7)));
        assert_eq!(value.into_box().downcast().ok(), Some(Box::new(Meters(7))));

        // The first function pointer coerces to the second, yet they are different types.
        type General = for<'a> fn(&'a u8);
        type Static = fn(&'static u8);
        let mut value = erase::<General>(|_| {});
        assert!(value.downcast_ref::<Static>().is_none());
        assert!(value.downcast_mut::<Static>().is_none());
        assert!(value.downcast_ref::<General>().is_some());
    }

    #[test]
    fn values_of_unusual_layout_are_read_in_place_and_dropped_once() {
        #[repr(align(64))]
        struct Aligned(u8, #[allow(dead_code)] Rc<()>);

        let drops = Rc::new(());
        let mut value = erase(Aligned(1, drops.clone()));
        value.downcast_mut::<Aligned>().unwrap().0 = 9;
        let found = value.downcast_ref::<Aligned>().unwrap();
        assert_eq!((found.0, found as *const Aligned as usize % 64), (9, 0));
        drop(value);
        assert_eq!(Rc::strong_count(&drops), 1);

        assert_eq!(erase(()).downcast_ref(), Some(&()));
        assert_eq!(erase([0u8; 0]).downcast_ref::<()>(), None);
    }
}
