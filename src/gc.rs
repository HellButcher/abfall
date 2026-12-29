//! Garbage collector context and main API
//!
//! This module provides thread-local GC context management via `GcContext`.
//! Each thread has its own heap, accessed through a RAII guard.

use crate::heap::{GcOptions, Heap};
use crate::trace::Trace;
use core::ptr::NonNull;
use std::cell::Cell;
use std::ops::Deref;
use std::pin::Pin;
use std::ptr;
use std::sync::Arc;

thread_local! {
    static CURRENT_CTX: Cell<*mut GcContextInner> = const { Cell::new(ptr::null_mut()) };
}

/// Set the current thread-local heap
fn set_current_context(ptr: NonNull<GcContextInner>) {
    CURRENT_CTX.with(|tls| {
        if !tls.get().is_null() {
            panic!("A GcContext is already set for this thread");
        }
        tls.set(ptr.as_ptr());
    });
}

fn reset_current_context(ptr: NonNull<GcContextInner>) {
    CURRENT_CTX.with(|tls| {
        if tls.get().addr() == ptr.as_ptr().addr() {
            tls.set(ptr::null_mut());
        }
    });
}

pub(crate) fn with_current_context(f: impl FnOnce(&GcContextInner)) -> bool {
    CURRENT_CTX.with(|tls| {
        if let Some(ctx) = NonNull::new(tls.get()) {
            // SAFETY: ctx_ptr is valid as long as the GcContext is alive
            let ctx = unsafe { ctx.as_ref() };
            f(ctx);
            true
        } else {
            false
        }
    })
}

pub(crate) struct GcContextInner {
    pub heap: Arc<Heap>,
    _marker: std::marker::PhantomData<*const ()>, // Makes GcContext !Send + !Sync
}

/// RAII guard for GC context
///
/// While this guard is alive, the thread has an active GC context.
/// Dropping the guard clears the thread-local context.
///
/// GcContext is not Send or Sync because it manages a thread-local variable.
/// To share a heap across threads, clone the underlying heap and create a new
/// GcContext in each thread.
///
/// # Example
///
/// ```
/// use abfall::GcContext;
///
/// let ctx = GcContext::new();
/// let value = ctx.allocate(42);
/// // ctx is dropped here, clearing thread-local context
/// ```
pub struct GcContext(NonNull<GcContextInner>);

impl Default for GcContext {
    fn default() -> Self {
        Self::new()
    }
}

impl GcContext {
    /// Create a new GC context and a new Heap for the current thread
    ///
    /// Sets this as the active context for allocations in this thread.
    ///
    /// # Example
    ///
    /// ```
    /// use abfall::GcContext;
    ///
    /// let ctx = GcContext::new();
    /// let value = ctx.allocate(42);
    /// ```
    pub fn new() -> Self {
        let heap = Heap::new();
        Self::with_heap(heap)
    }

    pub fn off() -> Self {
        let heap = Heap::off();
        Self::with_heap(heap)
    }

    /// Create a new GC context and a new Heap with custom options
    pub fn with_options(options: GcOptions) -> Self {
        let heap = Heap::with_options(options);
        Self::with_heap(heap)
    }

    /// Create a new GC context for the current thread using a shared heap
    ///
    /// This allows multiple threads to share the same underlying heap,
    /// each with its own thread-local context.
    ///
    /// # Example
    ///
    /// ```
    /// use abfall::GcContext;
    /// use std::sync::Arc;
    /// use std::thread;
    ///
    /// let ctx = GcContext::new();
    /// let heap = Arc::clone(ctx.heap());
    ///
    /// let handle = thread::spawn(move || {
    ///     let ctx2 = GcContext::with_heap(heap);
    ///     let value = ctx2.allocate(42);
    ///     *value
    /// });
    ///
    /// let result = handle.join().unwrap();
    /// ```
    pub fn with_heap(heap: Arc<Heap>) -> Self {
        Self::make_current(Box::pin(GcContextInner {
            heap,
            _marker: std::marker::PhantomData,
        }))
    }

    fn make_current(pinned: Pin<Box<GcContextInner>>) -> Self {
        let r = Self(Box::into_non_null(Pin::into_inner(pinned)));
        set_current_context(r.0);
        r
    }

    /// Allocate an object on the GC heap
    ///
    /// `T` must be `Send`, because unreachable objects are dropped by
    /// whichever thread sweeps the heap (e.g. the background collector).
    ///
    /// Returns a `GcRoot` that keeps the object alive. The object is allocated
    /// in rooted state (root_count = 1). When all roots are dropped, it becomes
    /// eligible for collection.
    ///
    /// # Example
    ///
    /// ```
    /// use abfall::GcContext;
    ///
    /// let ctx = GcContext::new();
    /// let number = ctx.allocate(42);
    /// let text = ctx.allocate("Hello");
    /// assert_eq!(*number, 42);
    /// ```
    ///
    /// Values that are not `Send` cannot be allocated:
    ///
    /// ```compile_fail,E0277
    /// let ctx = abfall::GcContext::new();
    /// let rc = ctx.allocate(std::rc::Rc::new(1));
    /// ```
    pub fn allocate<T: Trace + Send + 'static>(&self, data: T) -> crate::GcRoot<'_, T> {
        self.heap().allocate(data)
    }

    /// Get reference to the underlying heap (for advanced use)
    pub fn heap(&self) -> &Arc<Heap> {
        &unsafe { self.0.as_ref() }.heap
    }
}

impl Drop for GcContext {
    fn drop(&mut self) {
        // Clear thread-local heap when context is dropped
        reset_current_context(self.0);
        let boxed = unsafe { Box::from_non_null(self.0) };
        drop(boxed);
    }
}

impl Deref for GcContext {
    type Target = Arc<Heap>;

    #[inline]
    fn deref(&self) -> &Arc<Heap> {
        self.heap()
    }
}
