//! Trace trait for garbage collection
//!
//! This module provides the `Trace` trait that types must implement to participate
//! in garbage collection. The trait allows the GC to traverse object graphs and
//! mark reachable objects.

use crate::gc_box::GcHeader;
use core::ptr::NonNull;
use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    convert::Infallible,
};

/// A tracer for marking reachable objects
///
/// Used during the mark phase to traverse the object graph.
/// Each thread can have its own tracer that accumulates gray objects,
/// which are then merged back to the shared gray queue.
pub struct Tracer(Vec<NonNull<GcHeader>>);

impl Tracer {
    /// Create a new tracer without heap reference (for internal GC use)
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }
    /// Append this tracer's accumulated work to a destination
    pub(crate) fn append_to(&mut self, dest: &mut Vec<NonNull<GcHeader>>) {
        dest.append(&mut self.0);
    }

    /// Steal work from a list of gray objects
    pub(crate) fn steal_from(&mut self, mut num_items: usize, src: &mut Vec<NonNull<GcHeader>>) -> bool {
        if src.is_empty() || num_items == 0 {
            return false;
        }
        // move num_items from src to self
        while num_items > 0 {
            if let Some(item) = src.pop() {
                self.0.push(item);
                num_items -= 1;
            } else {
                break;
            }
        }
        true
    }

    /// Pop a gray object from local work queue
    pub(crate) fn pop_work(&mut self) -> Option<NonNull<GcHeader>> {
        self.0.pop()
    }

    pub(crate) fn has_work(&mut self) -> bool {
        !self.0.is_empty()
    }

    /// Mark an object as reachable
    ///
    /// Adds the object to the gray queue for processing if it's currently white
    pub fn mark<T: Trace>(&mut self, ptr: &crate::GcPtr<T>) {
        let header_ptr = ptr.header_nonnull();
        if T::NO_TRACE {
            // Immediately mark black if no tracing is needed
            unsafe { header_ptr.as_ref() }.state.mark_black();
        } else {
            unsafe { self.mark_header(header_ptr) };
        }
    }

    /// # Safety
    /// `header` must point to the header of a live `GcBox` and carry provenance
    /// for the whole box (it is later used to access the data during tracing).
    pub(crate) unsafe fn mark_header(&mut self, header: NonNull<GcHeader>) {
        if unsafe { header.as_ref() }.state.mark_white_to_gray() {
            // Enqueue for scanning
            self.0.push(header);
        }
    }
}

/// Trait for types that can be traced by the garbage collector
///
/// # Safety
///
/// Implementations must call `tracer.mark()` on all `GcPtr` fields.
/// Failing to trace all GC pointers will result in premature collection
/// and use-after-free bugs.
///
/// `trace` is called by the collector, possibly on another thread and
/// concurrently with the thread owning the object. It must only read data
/// that is not mutated concurrently (e.g. immutable fields and `GcCell`s).
///
/// # Example
///
/// ```
/// use abfall::{Trace, Tracer, GcPtr, GcRoot};
///
/// struct Node {
///     value: i32,
///     next: Option<GcPtr<Node>>,
/// }
///
/// unsafe impl Trace for Node {
///     fn trace(&self, tracer: &mut Tracer) {
///         if let Some(ref next) = self.next {
///             tracer.mark(next);
///         }
///     }
/// }
/// ```
pub unsafe trait Trace {
    const NO_TRACE: bool = false;

    /// Trace all GC pointers in this object
    fn trace(&self, tracer: &mut Tracer);
}

macro_rules! impl_no_trace {
    ($(impl$([$($tt:tt)*])? for $ty:ty);* $(;)?) => {
        $(
            unsafe impl$(<$($tt)*>)? Trace for $ty {
                const NO_TRACE: bool = true;
                fn trace(&self, _tracer: &mut Tracer) {
                    // Nothing to trace
                }
            }
        )*
    };
}

impl_no_trace! {
    impl for ();
    impl for i8;
    impl for i16;
    impl for i32;
    impl for i64;
    impl for i128;
    impl for isize;
    impl for u8;
    impl for u16;
    impl for u32;
    impl for u64;
    impl for u128;
    impl for usize;
    impl for f32;
    impl for f64;
    impl for bool;
    impl for char;
    impl for String;
    impl for &str;
    impl for Infallible;
    impl[T] for std::marker::PhantomData<T>;
}

macro_rules! impl_trace_deref {
    ($(impl<$i:ident> for $ty:ty);* $(;)?) => {
        $(
            unsafe impl<$i: Trace> Trace for $ty {
                const NO_TRACE: bool = $i::NO_TRACE;
                fn trace(&self, tracer: &mut Tracer) {
                    $i::trace(self, tracer);
                }
            }
        )*
    };
}

impl_trace_deref! {
    impl<T> for Box<T>;
    impl<T> for std::rc::Rc<T>;
    impl<T> for std::sync::Arc<T>;
}

macro_rules! impl_trace_iterable {
    ($(impl<$i:ident> for $ty:ty);* $(;)?) => {
        $(
            unsafe impl<$i: Trace> Trace for $ty {
                const NO_TRACE: bool = $i::NO_TRACE;
                fn trace(&self, tracer: &mut Tracer) {
                    for item in self {
                        item.trace(tracer);
                    }
                }
            }
        )*
    };
}

impl_trace_iterable! {
    impl<T> for Vec<T>;
    impl<T> for VecDeque<T>;
    impl<T> for HashSet<T>;
    impl<T> for BTreeSet<T>;
}

macro_rules! impl_trace_map {
    ($(impl<$i:ident, $j:ident> for $ty:ty);* $(;)?) => {
        $(
            unsafe impl<$i: Trace,$j: Trace> Trace for $ty {
                const NO_TRACE: bool = $i::NO_TRACE && $j::NO_TRACE;
                fn trace(&self, tracer: &mut Tracer) {
                    for (k,v) in self.iter() {
                        k.trace(tracer);
                        v.trace(tracer);
                    }
                }
            }
        )*
    };
}

impl_trace_map! {
    impl<K,V> for std::collections::HashMap<K,V>;
    impl<K,V> for std::collections::BTreeMap<K,V>;
}

unsafe impl<T: Trace, E: Trace> Trace for Result<T, E> {
    const NO_TRACE: bool = T::NO_TRACE && E::NO_TRACE;
    fn trace(&self, tracer: &mut Tracer) {
        match self {
            Ok(value) => value.trace(tracer),
            Err(err) => err.trace(tracer),
        }
    }
}

unsafe impl<T: Trace> Trace for Option<T> {
    const NO_TRACE: bool = T::NO_TRACE;
    fn trace(&self, tracer: &mut Tracer) {
        if let Some(value) = self {
            value.trace(tracer);
        }
    }
}
unsafe impl<T: Trace, const N: usize> Trace for [T; N] {
    const NO_TRACE: bool = T::NO_TRACE;
    fn trace(&self, tracer: &mut Tracer) {
        for item in self {
            item.trace(tracer);
        }
    }
}
