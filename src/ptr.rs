//! Smart pointer types for GC-managed objects
//!
//! `GcPtr<T>` is a lightweight pointer (pointer-sized, Copy) to a GC object.
//! It does not implement Deref and does not manage root counts.
//!
//! `GcRoot<'gc, T>` is a rooted pointer that manages root counts and implements Deref
//! for access to the underlying value. Objects remain alive as long as at least
//! one `GcRoot` exists pointing to them. A `GcRoot` borrows the heap it was
//! created from, so it cannot outlive it.

use crate::gc_box::{GcBox, GcHeader};
use crate::{GcContext, Heap, Trace, Tracer};
use std::ops::Deref;
use std::ptr::NonNull;

/// Lightweight pointer to a GC-managed object
///
/// `GcPtr<T>` is a simple Copy pointer that does not manage root counts.
/// It does NOT implement Deref. To access the underlying value, you must
/// convert it to a `GcRoot` first (which increments the root count).
///
/// **Size**: GcPtr is pointer-sized (8 bytes on 64-bit).
///
/// Use `GcPtr` in data structures to reference other GC objects without
/// creating circular root references. Use `GcRoot` to keep objects alive.
#[repr(transparent)]
pub struct GcPtr<T: ?Sized>(NonNull<GcBox<T>>);

impl<T: ?Sized> GcPtr<T> {
    /// Create a GcPtr from a raw pointer (for internal use or future API)
    #[inline]
    #[allow(dead_code)]
    pub(crate) fn new(ptr: NonNull<GcBox<T>>) -> Self {
        Self(ptr)
    }

    /// Convert this pointer to a rooted pointer
    ///
    /// Increments the root count, ensuring the object stays alive
    /// as long as the returned `GcRoot` exists.
    ///
    /// # Safety
    ///
    /// The pointer must be valid and point to a live GC object allocated
    /// in the heap of `ctx`. If `T` is not `Sync`, the object must not be
    /// accessed from more than one thread.
    #[inline]
    pub unsafe fn root<'gc>(self, ctx: &'gc GcContext) -> GcRoot<'gc, T> {
        unsafe { self.root_in(ctx.heap()) }
    }

    /// # Safety
    /// See [`GcPtr::root`]; `heap` must be the heap of the object.
    #[inline]
    pub(crate) unsafe fn root_in<'gc>(self, heap: &'gc Heap) -> GcRoot<'gc, T> {
        unsafe { heap.root_added(self.header_nonnull()) };
        GcRoot { ptr: self, heap }
    }

    /// Get a raw pointer to the managed object
    ///
    /// # Safety
    ///
    /// The returned pointer is only valid as long as the object is reachable
    /// from some root.
    #[inline]
    pub fn as_ptr(&self) -> *const T {
        unsafe { &raw const (*self.0.as_ptr()).data }
    }

    /// Get a NonNull pointer to the managed object
    ///
    /// # Safety
    ///
    /// The returned pointer is only valid as long as the object is reachable
    /// from some root.
    #[inline]
    pub fn as_non_null(&self) -> NonNull<T> {
        unsafe { NonNull::new_unchecked(&raw mut (*self.0.as_ptr()).data) }
    }

    /// Header pointer that keeps provenance for the whole `GcBox`
    #[inline]
    pub(crate) fn header_nonnull(&self) -> NonNull<GcHeader> {
        // SAFETY: field projection on a valid pointer; no reference is created
        unsafe { NonNull::new_unchecked(&raw mut (*self.0.as_ptr()).header) }
    }
}

impl<T: ?Sized> Copy for GcPtr<T> {}
impl<T: ?Sized> Clone for GcPtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}

// `GcPtr` gives no access to `T` without the unsafe `root`, whose contract
// covers sharing non-`Sync` values across threads; objects are dropped by the
// sweeper thread, which `allocate` already guards with `T: Send`.
unsafe impl<T: Send> Send for GcPtr<T> {}
unsafe impl<T: Send> Sync for GcPtr<T> {}

/// Rooted pointer to a GC-managed object
///
/// `GcRoot<'gc, T>` is a rooted reference that keeps the object alive.
/// It implements `Deref` for transparent access to the underlying value.
/// Following Rc/Arc semantics, only provides shared references.
///
/// Objects are allocated in rooted state and `allocate()` returns `GcRoot`.
/// Clone a `GcRoot` to create another root. Drop all roots to make the object
/// eligible for collection.
///
/// Roots can only be created through a [`GcContext`] (`allocate`,
/// [`GcPtr::root`]) and borrow it, so a `GcRoot` cannot outlive the context.
/// Because a context is bound to its thread (and is the thread's only
/// context), every object reached through a `GcRoot` on this thread belongs
/// to the heap of the thread's current context. This is what lets
/// [`GcCell::set`](crate::GcCell::set) find the right heap for its write
/// barrier. A `GcRoot` may only leave the thread if `T: Send + Sync`, which
/// excludes values containing a (`!Sync`) `GcCell`.
///
/// ```compile_fail
/// let root = {
///     let ctx = abfall::GcContext::new();
///     ctx.allocate(42)
/// }; // error: `ctx` does not live long enough
/// ```
///
/// An object containing a `GcCell` cannot be accessed from another thread,
/// whose current context (if any) would not run the write barrier:
///
/// ```compile_fail,E0277
/// use abfall::{GcCell, GcContext, GcPtr};
/// let ctx = GcContext::new();
/// let cell = ctx.allocate(GcCell::new(None::<GcPtr<i32>>));
/// std::thread::scope(|s| {
///     s.spawn(|| cell.set(None));
/// });
/// ```
///
pub struct GcRoot<'gc, T: ?Sized> {
    ptr: GcPtr<T>,
    heap: &'gc Heap,
}

impl<'gc, T: ?Sized> GcRoot<'gc, T> {
    /// Create a new GcRoot from a NonNull pointer
    ///
    /// Used internally during allocation.
    ///
    /// # Safety
    /// `ptr` must be allocated in `heap` and already have its root count
    /// initialized to 1 (which is owned by the returned root).
    #[inline]
    pub(crate) unsafe fn new_from_nonnull(ptr: NonNull<GcBox<T>>, heap: &'gc Heap) -> Self {
        Self {
            ptr: GcPtr(ptr),
            heap,
        }
    }

    /// Get the underlying GcPtr
    ///
    /// Use this to store non-rooting references in data structures.
    #[inline]
    pub fn as_ptr(&self) -> GcPtr<T> {
        self.ptr
    }

    /// The heap this object is allocated in
    #[inline]
    pub fn heap(&self) -> &'gc Heap {
        self.heap
    }
}

impl<T: ?Sized> Deref for GcRoot<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        unsafe { &self.ptr.0.as_ref().data }
    }
}

impl<T: ?Sized> Clone for GcRoot<'_, T> {
    #[inline]
    fn clone(&self) -> Self {
        unsafe { self.ptr.root_in(self.heap) }
    }
}

impl<T: ?Sized> Drop for GcRoot<'_, T> {
    #[inline]
    fn drop(&mut self) {
        unsafe { self.heap.root_dropped(self.ptr.header_nonnull()) };
    }
}

unsafe impl<T: Send + Sync> Send for GcRoot<'_, T> {}
unsafe impl<T: Send + Sync> Sync for GcRoot<'_, T> {}

// GcPtr implements Trace - it marks itself as reachable
unsafe impl<T: Trace> Trace for GcPtr<T> {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.mark(self);
    }
}
