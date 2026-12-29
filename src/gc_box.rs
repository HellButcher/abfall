//! GC object layout and metadata
//!
//! This module defines the internal structure of garbage-collected objects,
//! including the header, vtable, and container.

use crate::color::GcState;
use crate::trace::{Trace, Tracer};
use core::any::TypeId;
use core::ptr::{NonNull, null_mut};
use core::alloc::Layout;
use core::sync::atomic::AtomicPtr;

/// Type-erased virtual table for GC operations
///
/// This vtable contains all type-specific operations needed for GC,
/// stored statically to avoid per-object overhead.
pub struct GcVTable {
    /// Trace function for marking reachable objects
    pub trace: unsafe fn(NonNull<GcHeader>, &mut Tracer),

    /// Drop function - properly drops the object using Box::from_raw
    pub drop: unsafe fn(NonNull<GcHeader>),

    /// Layout of the complete GcBox<T>
    pub layout: Layout,

    /// Rust TypeId of the data type / inner type
    pub type_id: TypeId,
}

impl GcVTable {
    // For compile-time assertions
    const fn static_asserts<T: Trace>() {
        // header must be at offset 0 due to repr(C)
        assert!(std::mem::offset_of!(GcBox<T>, header) == 0);
    }

    /// Create a new vtable for type T (used in GcBox::VTABLE constant)
    const fn new<T: Trace + 'static>() -> Self {
        // For compile-time assertions
        let _: () = Self::static_asserts::<T>();

        unsafe fn trace_noop(_header: NonNull<GcHeader>, _tracer: &mut Tracer) {
            // No-op trace for types that have NO_TRACE=true
        }

        unsafe fn trace_impl<T: Trace + 'static>(header: NonNull<GcHeader>, tracer: &mut Tracer) {
            let data = unsafe { &GcBox::<T>::nonnull_from_header(header).as_ref().data };
            data.trace(tracer);
        }

        unsafe fn drop_impl<T: Trace + 'static>(ptr: NonNull<GcHeader>) {
            #[cfg(debug_assertions)]
            unsafe {
                GcBox::<T>::assert_type(ptr.as_ref());
            }
            unsafe {
                // Calculate GcBox pointer from header pointer using offset
                // SAFETY: GcBox is repr(C) so header is at offset 0
                let gc_box_ptr = GcBox::<T>::nonnull_from_header(ptr);
                let boxed = Box::from_non_null(gc_box_ptr);
                drop(boxed);
            }
        }

        Self {
            trace: if T::NO_TRACE {
                trace_noop
            } else {
                trace_impl::<T>
            },
            drop: drop_impl::<T>,
            layout: Layout::new::<GcBox<T>>(),
            type_id: TypeId::of::<T>(),
        }
    }
}

/// Type-erased header for all GC objects
///
/// This header is shared by all `GcBox<T>` instances and allows
/// uniform handling of objects in the allocation list.
pub struct GcHeader {
    /// Combined tri-color marking color and root count
    pub state: GcState,
    /// Next pointer in the intrusive linked list
    pub next: AtomicPtr<GcHeader>,
    /// Static vtable reference for type-erased operations
    pub vtable: &'static GcVTable,
}

impl GcHeader {
    #[inline]
    fn new(vtable: &'static GcVTable) -> Self {
        Self {
            state: GcState::new_rooted(), // already rooted (allocation safety)
            next: AtomicPtr::new(null_mut()),
            vtable,
        }
    }

    /// Check if the object is collectable after marking: white and not a root
    #[inline]
    pub fn is_white(&self) -> bool {
        self.state.is_white_unrooted()
    }
}

/// A garbage collected object with metadata
///
/// `GcBox` wraps a value with GC metadata including color and root status.
///
/// SAFETY: repr(C) ensures that `header` is always at offset 0, making it
/// safe to cast between `*GcHeader` and `*GcBox<T>`.
#[repr(C)]
pub struct GcBox<T: ?Sized> {
    pub header: GcHeader,
    pub data: T,
}

impl<T: Trace + 'static> GcBox<T> {
    const VTABLE: GcVTable = GcVTable::new::<T>();

    /// Allocate a new GcBox using Box (idiomatic Rust!)
    #[inline]
    pub(crate) fn new(data: T) -> Self {
        Self {
            header: GcHeader::new(&Self::VTABLE),
            data,
        }
    }

    /// Safety: The provided pointer must be a valid pointer to the `header`.
    pub(crate) fn is(ptr: &GcHeader) -> bool {
        ptr.vtable.type_id == Self::VTABLE.type_id
    }

    pub(crate) unsafe fn assert_type(ptr: &GcHeader) {
        if ! Self::is(ptr) {
            panic!("GcHeader {:p} is not of type {:?}", ptr, core::any::TypeId::of::<Self>())
        }
    }

    /// Safety: The provided pointer must be a valid pointer to the `header` field of a `GcBox<T>`.
    pub(crate) unsafe fn nonnull_from_header(ptr: NonNull<GcHeader>) -> NonNull<Self> {
        unsafe {
            ptr.cast::<u8>()
                .byte_sub(std::mem::offset_of!(GcBox<T>, header))
                .cast::<GcBox<T>>()
        }
    }
}
