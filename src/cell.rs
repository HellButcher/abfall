//! Interior mutability with write barriers for concurrent GC
//!
//! This module provides cells with write barriers for the tri-color marking algorithm:
//! - `GcCell<T>`: Stores traceable value with write barrier
//!
//! For non-traced types (primitives, etc.), use `std::cell::Cell<T>` directly since
//! they cannot contain GC pointers and don't need write barriers.

use crate::{
    gc::with_current_context,
    trace::{Trace, Tracer},
};
use std::cell::UnsafeCell;

/// Cell for storing GC-traceable values with write barrier
///
/// `GcCell` enables mutation of values while maintaining the
/// tri-color invariant during concurrent marking.
///
/// # Write Barrier
///
/// When a value is stored during marking, the cell shades the old and the
/// new value gray using the heap of the thread's current [`GcContext`](crate::GcContext).
/// GC objects can only be accessed through a `GcRoot`, which requires that
/// context to be alive on this thread. Without a current context, the cell
/// is not part of any GC heap and behaves like a plain `Cell`.
pub struct GcCell<T> {
    value: UnsafeCell<T>,
}

impl<T: Trace + Copy> GcCell<T> {
    #[inline]
    pub fn new(value: T) -> Self {
        Self {
            value: UnsafeCell::new(value),
        }
    }

    pub fn get(&self) -> T {
        unsafe { *self.value.get() }
    }

    /// Set the contained value with write barrier
    ///
    /// If marking is in progress, the old value (deletion barrier) and the
    /// new value (insertion barrier) are shaded gray, so neither the
    /// overwritten nor the newly stored pointers can be lost by the
    /// concurrent marker.
    pub fn set(&self, new_value: T) {
        if !T::NO_TRACE {
            with_current_context(|ctx| {
                ctx.heap.shade_with(|tracer| {
                    // SAFETY: GcCell is !Sync, only this thread writes the value
                    unsafe { (*self.value.get()).trace(tracer) };
                    new_value.trace(tracer);
                });
            });
        }
        unsafe {
            *self.value.get() = new_value;
        }
    }
}

impl<T> std::fmt::Debug for GcCell<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GcCell").finish_non_exhaustive()
    }
}

unsafe impl<T: Trace> Trace for GcCell<T> {
    // Values without GC pointers are never read by the collector, so the
    // collector cannot race with `set` on them.
    const NO_TRACE: bool = T::NO_TRACE;

    fn trace(&self, tracer: &mut Tracer) {
        if !T::NO_TRACE {
            unsafe {
                (*self.value.get()).trace(tracer);
            }
        }
    }
}

unsafe impl<T: Send> Send for GcCell<T> {}
//unsafe impl<T: Sync> Sync for GcCell<T> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GcContext;

    #[test]
    fn test_gcptrcell_basic() {
        let ctx = GcContext::new();
        let value1 = ctx.allocate(10);
        let value2 = ctx.allocate(20);

        let cell = GcCell::new(value1.as_ptr());
        let retrieved = unsafe { cell.get().root(&ctx) };
        assert_eq!(*retrieved, 10);

        cell.set(value2.as_ptr());
        let retrieved = unsafe { cell.get().root(&ctx) };
        assert_eq!(*retrieved, 20);
    }

    #[test]
    fn test_gcptrcell_write_barrier() {
        let ctx = GcContext::off();
        let value1 = ctx.allocate(10);
        let value2_unrooted = ctx.allocate(20).as_ptr();

        let cell_ptr = ctx.allocate(GcCell::new(value1.as_ptr()));

        let old_allocated = ctx.heap().bytes_allocated();

        // marking without terminating it (partial marking step for test)
        ctx.heap().test_mark_without_finishing();

        assert!(
            unsafe { value2_unrooted.header_nonnull().as_ref() }.is_white(),
            "Value2 should still be white here"
        );

        // Mutation during marking - write barrier should shade value2
        cell_ptr.set(value2_unrooted);

        assert!(
            !unsafe { value2_unrooted.header_nonnull().as_ref() }.is_white(),
            "Value2 is now gray after write barrier"
        );

        // Finish marking and sweep
        ctx.heap().test_finish_cycle();

        let new_allocated = ctx.heap().bytes_allocated();
        assert_eq!(
            new_allocated, old_allocated,
            "No allocations should be freed"
        );

        assert_eq!(unsafe { *value2_unrooted.as_ptr() }, 20);
    }
}
