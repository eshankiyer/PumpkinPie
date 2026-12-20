use pumpkin_util::identifier::Identifier;
use std::{any::Any, ops::Deref};
use std::sync::RwLockReadGuard;

use crate::builder::RegistryBuilder;

pub enum RegistryRef<'a, T: ?Sized> {
    Borrowed(&'a T),
    Locked(MappedReadGuard<'a, T>),
}

impl<T: ?Sized> Deref for RegistryRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(value) => value,
            Self::Locked(guard) => guard,
        }
    }
}

/// A read guard that dereferences to a value borrowed from the data protected
/// by a `std::sync::RwLock`, keeping the lock held for as long as it lives.
pub struct MappedReadGuard<'a, T: ?Sized> {
    // Must be dropped before `_guard`.
    value: &'a T,
    // Keeps the lock held so `value` cannot be mutated or freed.
    _guard: Box<dyn Sync + 'a>,
}

impl<'a, T: ?Sized> MappedReadGuard<'a, T> {
    pub fn new(guard: RwLockReadGuard<'a, T>) -> Self
    where
        T: Sized + Sync,
    {
        let value: *const T = &raw const *guard;

        // SAFETY:
        //
        // `value` points into the data protected by the RwLock, not into the
        // guard itself, so moving the guard into the box does not invalidate it.
        // The guard is stored alongside the reference and outlives it (field
        // declaration order), so the data stays valid and cannot be mutated
        // while the reference is reachable.
        let value = unsafe { &*value };

        Self {
            value,
            _guard: Box::new(guard),
        }
    }

    pub fn try_map<U: Sync + 'a>(
        guard: RwLockReadGuard<'a, U>,
        f: impl FnOnce(&U) -> Option<&T>,
    ) -> Result<Self, RwLockReadGuard<'a, U>> {
        let Some(value) = f(&guard).map(std::ptr::from_ref::<T>) else {
            return Err(guard);
        };

        // SAFETY:
        //
        // `value` was derived from a shared borrow of the data protected by the
        // RwLock, not of the guard itself, so moving the guard into the box does
        // not invalidate it. The guard is stored alongside the reference and
        // outlives it (field declaration order), so the data stays valid and
        // cannot be mutated while the reference is reachable.
        let value = unsafe { &*value };

        Ok(Self {
            value,
            _guard: Box::new(guard),
        })
    }
}

impl<T: ?Sized> Deref for MappedReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        self.value
    }
}

impl<T: ?Sized + std::fmt::Debug> std::fmt::Debug for RegistryRef<'_, T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.deref().fmt(formatter)
    }
}

pub struct ErasedRegistryRef<'a> {
    inner: Box<dyn Deref<Target = dyn Any + Send + Sync> + Sync + 'a>,
}

impl<'a> ErasedRegistryRef<'a> {
    pub(crate) fn new<T>(value: RegistryRef<'a, T>) -> Self
    where
        T: Send + Sync + 'static,
    {
        Self {
            inner: Box::new(ErasedRegistryRefInner(value)),
        }
    }

    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.deref().downcast_ref()
    }
}

impl Deref for ErasedRegistryRef<'_> {
    type Target = dyn Any + Send + Sync;

    fn deref(&self) -> &Self::Target {
        &*self.inner
    }
}

struct ErasedRegistryRefInner<'a, T>(RegistryRef<'a, T>);

impl<T> Deref for ErasedRegistryRefInner<'_, T>
where
    T: Send + Sync + 'static,
{
    type Target = dyn Any + Send + Sync;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

pub struct LockedIterator<'a, T>
where
    T: Send + Sync + 'static,
{
    // Must be dropped before `guard`.
    iterator: Box<dyn Iterator<Item = (&'a Identifier, &'a T)> + 'a>,
    // Keeps the underlying registry alive and prevents mutation.
    _guard: MappedReadGuard<'a, RegistryBuilder<T>>,
}

impl<'a, T> LockedIterator<'a, T>
where
    T: Send + Sync + 'static,
{
    pub fn new(guard: MappedReadGuard<'a, RegistryBuilder<T>>) -> Self {
        let iterator = guard.iter();

        // SAFETY:
        //
        // `iterator` contains references into the RegistryBuilder protected by
        // `guard`.
        //
        // The guard is stored in the returned LockedIterator, so:
        // - the RegistryBuilder cannot be mutated while iteration is active;
        // - the referenced RegistryBuilder remains valid;
        // - `iterator` is dropped before `guard`, due to field declaration order.
        //
        // Moving the guard does not move the RegistryBuilder itself.
        let iterator = unsafe {
            std::mem::transmute::<
                Box<dyn Iterator<Item = (&Identifier, &T)> + '_>,
                Box<dyn Iterator<Item = (&'a Identifier, &'a T)> + 'a>,
            >(Box::new(iterator))
        };

        Self {
            iterator,
            _guard: guard,
        }
    }
}

impl<'a, T> Iterator for LockedIterator<'a, T>
where
    T: Send + Sync + 'static,
{
    type Item = (&'a Identifier, &'a T);

    fn next(&mut self) -> Option<Self::Item> {
        self.iterator.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iterator.size_hint()
    }
}
pub struct DynIterator<'a, T> {
    inner: Box<dyn Iterator<Item = T> + 'a>,
}

impl<'a, T> DynIterator<'a, T> {
    pub fn new<I>(iterator: I) -> Self
    where
        I: Iterator<Item = T> + 'a,
    {
        Self {
            inner: Box::new(iterator),
        }
    }
}

impl<T> Iterator for DynIterator<'_, T> {
    type Item = T;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}
