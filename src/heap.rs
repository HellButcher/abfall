//! Heap management and object storage
//!
//! This module provides the heap structure that stores GC-managed objects
//! and implements the mark and sweep phases of garbage collection.

use crate::gc_box::{GcBox, GcHeader};
use crate::ptr::GcRoot;
use crate::trace::{Trace, Tracer};
use core::ptr::NonNull;
use std::ptr::null_mut;
use std::sync::{Arc, Weak};
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// Shared gray queue
///
/// Marking may only terminate (Marking -> Sweeping) while holding this lock,
/// when `items` is empty and no tracer holds work stolen from it
/// (`holders == 0`). Mutator barriers shade objects only while holding this
/// lock and after re-checking that marking is still in progress, so no
/// object is shaded gray after marking has terminated.
struct GrayQueue {
    items: Vec<NonNull<GcHeader>>,
    /// Number of tracers currently holding work stolen from `items`
    holders: usize,
}

unsafe impl Send for GrayQueue {}
unsafe impl Sync for GrayQueue {}

impl GrayQueue {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            holders: 0,
        }
    }
}

struct StopState {
    mutex: parking_lot::Mutex<(usize, bool)>,
    condvar: parking_lot::Condvar,
}

/// Handle to the background thread. The thread only shares the stop state
/// (not the `Heap`), so dropping the last `Arc<Heap>` stops the thread.
struct StartStopJoinHandle {
    state: Arc<StopState>,
    handle: parking_lot::Mutex<Option<JoinHandle<()>>>,
}

impl StartStopJoinHandle {
    fn new() -> Self {
        Self {
            state: Arc::new(StopState {
                mutex: parking_lot::Mutex::new((0, false)),
                condvar: parking_lot::Condvar::new(),
            }),
            handle: parking_lot::Mutex::new(None),
        }
    }

    fn start(&self, f: impl FnOnce(StopCondition) + Send + 'static) -> bool {
        let mut handle = self.handle.lock();
        if handle.is_some() {
            return false; // already started
        }
        let counter = {
            let mut state = self.state.mutex.lock();
            state.0 += 1;
            state.1 = true;
            state.0
        };
        let c = StopCondition(counter, Arc::clone(&self.state));
        *handle = Some(std::thread::spawn(move || f(c)));
        true
    }

    fn stop(&self) -> bool {
        let Some(handle) = self.handle.lock().take() else {
            return false; // already stopped
        };
        {
            let mut state = self.state.mutex.lock();
            state.1 = false;
            self.state.condvar.notify_all();
        }
        // The heap may be dropped from the background thread itself (when it
        // held the last strong reference); it must not join itself.
        if handle.thread().id() != std::thread::current().id() {
            handle.join().unwrap();
        }
        true
    }

    fn is_started(&self) -> bool {
        self.handle.lock().is_some()
    }
}

impl Drop for StartStopJoinHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct StopCondition(usize, Arc<StopState>);

impl StopCondition {
    fn is_stopped_locked(&self, state: &(usize, bool)) -> bool {
        !state.1 || state.0 != self.0
    }

    /// Waits up to `timeout`; returns true if a stop was requested.
    fn wait_stopped(&self, timeout: Duration) -> bool {
        let mut state = self.1.mutex.lock();
        if self.is_stopped_locked(&state) {
            return true;
        }
        let _ = self.1.condvar.wait_for(&mut state, timeout);
        self.is_stopped_locked(&state)
    }

    fn is_stopped(&self) -> bool {
        self.is_stopped_locked(&self.1.mutex.lock())
    }
}

/// GC phase states
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum GcPhase {
    /// GC is idle, no collection in progress
    Idle = 0,
    /// GC is marking reachable objects
    Marking = 1,
    /// GC is sweeping unreachable objects
    Sweeping = 2,
}

impl From<u8> for GcPhase {
    fn from(value: u8) -> Self {
        match value {
            1 => GcPhase::Marking,
            2 => GcPhase::Sweeping,
            _ => GcPhase::Idle,
        }
    }
}

/// The garbage collected heap
///
/// Manages allocation and deallocation of GC objects using an intrusive
/// linked list, and implements the mark and sweep collection algorithm
/// with incremental marking support.
pub struct Heap {
    /// Head of the intrusive linked list of allocations
    head: AtomicPtr<GcHeader>,
    /// Garbage collection options
    options: GcOptions,
    /// Total bytes currently allocated
    bytes_allocated: AtomicUsize,
    /// Total number of objects currently allocated
    allocation_count: AtomicUsize,
    /// Current collection threshold in bytes
    current_threshold: AtomicUsize,
    /// Gray queue for incremental marking
    gray_queue: parking_lot::Mutex<GrayQueue>,
    /// Current GC phase
    phase: AtomicU8,
    /// Background GC thread handle
    bg_thread: StartStopJoinHandle,
}

#[derive(Clone, Copy, Debug)]
pub struct GcOptions {
    /// Interval between background collection attempts.
    ///
    /// If set to 0, background collection is disabled
    pub collection_interval: Duration,
    /// Work budget for incremental marking steps in background collection
    pub incremental_work_budget: usize,
    /// Work budget for mutator assist (0 = disabled)
    pub assist_work_budget: usize,
    /// Percentage threshold for triggering collection
    ///
    /// This is the percentage of additional memory usage since the last collection
    /// that will trigger a new collection.
    ///
    /// If set to 0 or usize::MAX, threshold-based collection is disabled
    pub threshold_percent: usize,
    /// Percentage threshold for shrinking the collection threshold
    ///
    /// Only applies the new threshold if the calculated threshold shrinks significantly.
    /// (below this percentage)
    ///
    /// 100 means always shrink, 0 means never shrink
    pub threshold_shrink_percent: usize,
    /// Initial & minimum threshold in bytes to trigger collection
    pub min_threshold_bytes: usize,
    /// Maximum allowed heap size in bytes
    pub limit_bytes: usize,
}

impl GcOptions {
    pub const DEFAULT: Self = Self {
        collection_interval: Duration::from_millis(100),
        incremental_work_budget: 100,
        assist_work_budget: 5,
        threshold_percent: 30,
        threshold_shrink_percent: 30,
        min_threshold_bytes: 1024 * 1024,
        limit_bytes: usize::MAX,
    };
    pub const OFF: Self = Self {
        collection_interval: Duration::from_millis(0),
        incremental_work_budget: usize::MAX,
        assist_work_budget: 0,
        threshold_percent: usize::MAX,
        threshold_shrink_percent: 0,
        min_threshold_bytes: usize::MAX,
        limit_bytes: usize::MAX,
    };

    #[inline]
    pub const fn new() -> Self {
        Self::DEFAULT
    }

    #[inline]
    pub const fn off() -> Self {
        Self::OFF
    }

    #[inline]
    fn is_threshold_off(&self) -> bool {
        self.threshold_percent == 0 || self.threshold_percent == !0
    }

    #[inline]
    fn is_limit_off(&self) -> bool {
        self.limit_bytes == usize::MAX
    }

    #[inline]
    fn is_background_collection_off(&self) -> bool {
        self.is_threshold_off() || self.collection_interval.as_millis() == 0
    }

    #[inline]
    fn is_completely_off(&self) -> bool {
        self.is_threshold_off() && self.is_limit_off()
    }

    /// pacing
    fn calculate_threshold(&self, old_threshold: usize, live_usage: usize) -> usize {
        if self.is_threshold_off() {
            usize::MAX
        } else {
            let new_threshold = live_usage + (live_usage * self.threshold_percent) / 100;
            if new_threshold < old_threshold {
                if self.threshold_shrink_percent == 0 {
                    return old_threshold;
                } else if self.threshold_shrink_percent < 100 {
                    let shrink_limit = (old_threshold * self.threshold_shrink_percent) / 100;
                    if new_threshold > shrink_limit {
                        return old_threshold;
                    }
                }
            }
            if new_threshold < self.min_threshold_bytes {
                self.min_threshold_bytes
            } else {
                new_threshold
            }
        }
    }
}

impl Default for GcOptions {
    #[inline]
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl Heap {
    pub fn new() -> Arc<Self> {
        Self::with_options(GcOptions::new())
    }

    pub fn off() -> Arc<Self> {
        Self::with_options(GcOptions::off())
    }

    pub fn with_options(options: GcOptions) -> Arc<Self> {
        let current_threshold = AtomicUsize::new(options.min_threshold_bytes);
        let heap = Arc::new(Self {
            head: AtomicPtr::new(null_mut()),
            options,
            bytes_allocated: AtomicUsize::new(0),
            allocation_count: AtomicUsize::new(0),
            current_threshold,
            gray_queue: parking_lot::Mutex::new(GrayQueue::new()),
            phase: AtomicU8::new(GcPhase::Idle as u8),
            bg_thread: StartStopJoinHandle::new(),
        });

        heap.start_background_collection();

        heap
    }

    /// Roots must only be created through a `GcContext` (see `GcRoot`), so this is
    /// crate-private.
    pub(crate) fn allocate<T: Trace + Send + 'static>(&self, data: T) -> GcRoot<'_, T> {
        // Mutator assist: help with marking if enabled
        if self.options.assist_work_budget > 0 && self.is_marking() {
            self.do_mark_incremental(self.options.assist_work_budget);
        }

        let ptr = Box::into_non_null(Box::new(GcBox::new(data)));
        let header = unsafe { &ptr.as_ref().header };
        let header_ptr = unsafe { &raw mut (*ptr.as_ptr()).header };
        
        let size = header.vtable.layout.size();

        loop {
            let current_head = self.head.load(Ordering::Acquire);
            // Insert at head of linked list atomically
            header.next.store(current_head, Ordering::Relaxed);
            if self
                .head
                .compare_exchange(
                    current_head,
                    header_ptr,
                    // SeqCst: either the root scan sees the new (rooted) object,
                    // or `is_marking` below sees the marking phase.
                    Ordering::SeqCst,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                break;
            }
        }

        self.bytes_allocated.fetch_add(size, Ordering::Relaxed);
        self.allocation_count.fetch_add(1, Ordering::Relaxed);

        // Allocated during marking: shade it so that the pointers it was
        // initialized with are traced.
        if self.is_marking() {
            unsafe { self.shade(NonNull::new_unchecked(header_ptr)) };
        }

        // Return as GcRoot (already rooted with root_count = 1)
        unsafe { GcRoot::new_from_nonnull(ptr, self) }
    }

    fn update_threshold(&self, live_bytes: usize) {
        let old_threshold = self.current_threshold.load(Ordering::Relaxed);
        let new_threshold = self.options.calculate_threshold(old_threshold, live_bytes);
        self.current_threshold
            .store(new_threshold, Ordering::Relaxed);
    }

    fn should_collect(&self) -> bool {
        if self.options.is_completely_off() {
            return false;
        }

        let allocated = self.bytes_allocated.load(Ordering::Relaxed);
        let threshold = self.current_threshold.load(Ordering::Relaxed);

        if !self.options.is_limit_off() && allocated > self.options.limit_bytes {
            return true;
        }

        allocated > threshold
    }

    /// Performs a full collection cycle and returns the bytes still allocated.
    ///
    /// If a cycle is already running (e.g. in the background thread), waits
    /// for it to finish first: objects shaded during that cycle survive it,
    /// so only a cycle started afterwards reclaims everything unreachable.
    ///
    /// Must not be called from a `Drop` impl of a GC object, which runs while
    /// sweeping (it would wait for itself).
    pub fn force_collect(&self) -> usize {
        while !self.try_mark_full() {
            std::thread::yield_now();
        }

        self.sweep_and_finish()
    }

    pub fn collect(&self) {
        if self.should_collect() {
            self.force_collect();
        }
    }

    /// Check if GC is currently in marking phase
    pub fn is_marking(&self) -> bool {
        GcPhase::from(self.phase.load(Ordering::SeqCst)) == GcPhase::Marking
    }

    /// Write/root barrier: runs `f` to shade objects if marking is in progress.
    ///
    /// Objects marked by the tracer passed to `f` are added to the gray queue.
    pub(crate) fn shade_with(&self, f: impl FnOnce(&mut Tracer)) {
        if !self.is_marking() {
            return;
        }
        let mut queue = self.gray_queue.lock();
        // Re-check under the lock: marking cannot terminate while we hold it.
        if !self.is_marking() {
            return;
        }
        let mut tracer = Tracer::new();
        f(&mut tracer);
        tracer.append_to(&mut queue.items);
    }

    /// Shades a single object gray if marking is in progress.
    ///
    /// # Safety
    /// `header` must point to the header of a `GcBox` that is alive at least
    /// until marking terminates (e.g. it is rooted, or was rooted when
    /// marking was observed) and carry provenance for the whole box.
    pub(crate) unsafe fn shade(&self, header: NonNull<GcHeader>) {
        // `header` may only be dereferenced while marking is in progress
        // (holding the gray-queue lock), see `root_dropped`.
        self.shade_with(|tracer| unsafe { tracer.mark_header(header) });
    }

    /// Root barrier for a new root of an existing object.
    ///
    /// # Safety
    /// `header` must point to the header of a live `GcBox` of this heap.
    pub(crate) unsafe fn root_added(&self, header: NonNull<GcHeader>) {
        let state = unsafe { &header.as_ref().state };
        state.inc_root();
        if state.is_white() {
            unsafe { self.shade(header) };
        }
    }

    /// Root barrier for a dropped root.
    ///
    /// # Safety
    /// `header` must point to the header of a `GcBox` of this heap that is
    /// rooted by the root being dropped.
    pub(crate) unsafe fn root_dropped(&self, header: NonNull<GcHeader>) {
        // After the decrement, the object may be freed by a concurrent sweep;
        // `shade` only touches it again while marking is still in progress.
        let prev = unsafe { header.as_ref() }.state.dec_root();
        if prev == 1 {
            // The last root is gone while marking: keep the object (and what
            // it references) alive for this cycle.
            unsafe { self.shade(header) };
        }
    }

    /// Try to transition to marking phase
    fn try_start_marking(&self) -> bool {
        self.phase
            .compare_exchange(
                GcPhase::Idle as u8,
                GcPhase::Marking as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// Try to terminate marking (Marking -> Sweeping)
    ///
    /// Succeeds only if no marking work is left anywhere. Must be called by the
    /// collector after merging its own tracer's work.
    fn try_finish_marking(&self) -> bool {
        let queue = self.gray_queue.lock();
        if queue.items.is_empty() && queue.holders == 0 {
            self.phase.store(GcPhase::Sweeping as u8, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Transition back to idle phase
    fn finish_gc(&self) {
        self.phase.store(GcPhase::Idle as u8, Ordering::Release);
    }

    pub(crate) fn try_mark_full(&self) -> bool {
        if !self.try_start_marking() {
            return false;
        }

        {
            let mut tracer = Tracer::new();

            // STW pause: scan roots
            self.do_mark_roots(&mut tracer);

            // Concurrent marking
            self.finish_marking(&mut tracer);
        }
        true
    }

    /// Starts marking and marks until the gray queue is empty, but keeps the
    /// marking phase active (so barriers stay enabled).
    #[cfg(test)]
    pub(crate) fn test_mark_without_finishing(&self) {
        assert!(self.try_start_marking());
        let mut tracer = Tracer::new();
        self.do_mark_roots(&mut tracer);
        while self.do_mark_with_tracer(&mut tracer, usize::MAX) > 0 {}
    }

    /// Completes the cycle started by `test_mark_without_finishing`.
    #[cfg(test)]
    pub(crate) fn test_finish_cycle(&self) -> usize {
        self.finish_marking(&mut Tracer::new());
        self.sweep_and_finish()
    }

    pub(crate) fn sweep_and_finish(&self) -> usize {
        let live_bytes = self.do_sweep();
        self.update_threshold(live_bytes);
        self.finish_gc();
        live_bytes
    }

    /// Merge tracer's local work back to the shared gray queue
    fn merge_work(&self, tracer: &mut Tracer) {
        let mut queue = self.gray_queue.lock();
        tracer.append_to(&mut queue.items);
    }

    /// Process marking work using a tracer
    ///
    /// Steals work, processes it locally, then merges new work back
    fn do_mark_with_tracer(&self, tracer: &mut Tracer, work_budget: usize) -> usize {
        let mut work_done = 0;
        let mut holding = false;

        while work_done < work_budget {
            // Try to get work from tracer's local queue first
            let ptr = if let Some(p) = tracer.pop_work() {
                p
            } else {
                // Local queue empty, try to steal from shared queue
                const BATCH_SIZE: usize = 8;
                let mut queue = self.gray_queue.lock();
                if !tracer.steal_from(BATCH_SIZE, &mut queue.items) {
                    // No work available anywhere
                    break;
                }
                if !holding {
                    queue.holders += 1;
                    holding = true;
                }
                continue;
            };

            // Process one object
            let header: &GcHeader = unsafe { ptr.as_ref() };
            unsafe {
                (header.vtable.trace)(ptr, tracer);
            }
            header.state.mark_black();

            work_done += 1;
        }

        // Merge any newly discovered work back to shared queue
        if tracer.has_work() || holding {
            let mut queue = self.gray_queue.lock();
            tracer.append_to(&mut queue.items);
            if holding {
                queue.holders -= 1;
            }
        }

        work_done
    }

    /// Perform a bounded amount of incremental marking work
    ///
    /// Returns true if no work was found
    fn do_mark_incremental(&self, work_budget: usize) -> bool {
        let mut tracer = Tracer::new();
        let work_done = self.do_mark_with_tracer(&mut tracer, work_budget);
        work_done == 0
    }

    /// Mark until marking terminates
    fn finish_marking(&self, tracer: &mut Tracer) {
        while self.do_mark_with_tracer(tracer, self.options.incremental_work_budget) > 0
            || !self.try_finish_marking()
        {
            // Other tracers (mutator assists) may still hold work
            std::thread::yield_now();
        }
    }

    fn do_mark_roots(&self, tracer: &mut Tracer) {
        // Walk the linked list to find roots
        let mut current_ptr = self.head.load(Ordering::SeqCst);
        while let Some(current) = NonNull::new(current_ptr) {
            let header: &GcHeader = unsafe { current.as_ref() };
            let next_ptr: *mut GcHeader = header.next.load(Ordering::Acquire);
            if header.state.is_root() {
                unsafe { tracer.mark_header(current) };
            }
            current_ptr = next_ptr;
        }

        // Merge roots into shared gray queue
        self.merge_work(tracer);
    }

    fn do_sweep(&self) -> usize {
        let mut bytes_freed = 0;
        let mut num_freed = 0;

        let mut current_ptr: *mut GcHeader = self.head.load(Ordering::Acquire);
        let mut prev_next: &AtomicPtr<GcHeader> = &self.head;

        while let Some(current) = NonNull::new(current_ptr) {
            let header: &GcHeader = unsafe { current.as_ref() };
            let next_ptr: *mut GcHeader = header.next.load(Ordering::Acquire);

            // Check if object should be collected
            if header.is_white() {
                // Remove from list by updating previous node's next pointer.
                // Allocators concurrently push onto `head`, so unlinking from
                // the head must CAS; on failure, new nodes were pushed in front
                // of `current` and its predecessor is found among them.
                if !core::ptr::eq(prev_next, &self.head) {
                    prev_next.store(next_ptr, Ordering::Release);
                } else if self
                    .head
                    .compare_exchange(current_ptr, next_ptr, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    let mut p = self.head.load(Ordering::Acquire);
                    loop {
                        // SAFETY: only the sweeper frees nodes, so all nodes in front of `current` are alive
                        let h: &GcHeader = unsafe { &*p };
                        let n = h.next.load(Ordering::Acquire);
                        if n == current_ptr {
                            prev_next = &h.next;
                            break;
                        }
                        p = n;
                    }
                    prev_next.store(next_ptr, Ordering::Release);
                }

                // Get size from vtable and call drop function
                let size = header.vtable.layout.size();
                unsafe {
                    (header.vtable.drop)(current); // Proper Drop via Box::from_raw!
                }
                bytes_freed += size;
                num_freed += 1;

                // keeping same prev
            } else {
                // Reset color for next cycle
                header.state.reset_white();

                // Move both forward
                prev_next = &header.next;
            }
            current_ptr = next_ptr;
        }

        let bytes_allocated = self.bytes_allocated.fetch_sub(bytes_freed, Ordering::Relaxed) - bytes_freed;
        self.allocation_count.fetch_sub(num_freed, Ordering::Relaxed);
        // The phase is reset by `sweep_and_finish`; resetting it here as well
        // would let a second collector start before this cycle has finished.
        bytes_allocated
    }

    pub fn bytes_allocated(&self) -> usize {
        self.bytes_allocated.load(Ordering::Relaxed)
    }

    pub fn allocation_count(&self) -> usize {
        self.allocation_count.load(Ordering::Relaxed)
    }

    pub fn start_background_collection(self: &Arc<Self>) -> bool {
        if self.options.is_background_collection_off() || self.bg_thread.is_started() {
            return false;
        }

        let heap_weak = Arc::downgrade(self);
        let interval = self.options.collection_interval;
        self.bg_thread.start(move |c| {
            background_gc_thread(heap_weak, interval, c);
        })
    }

    pub fn stop_background_collection(&self) -> bool {
        self.bg_thread.stop()
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        let mut current_ptr = self.head.load(Ordering::Acquire);

        while let Some(current) = NonNull::new(current_ptr) {
            let header: &GcHeader = unsafe { current.as_ref() };
            let next_ptr: *mut GcHeader = header.next.load(Ordering::Acquire);

            // Use vtable drop for proper Drop semantics
            unsafe {
                (header.vtable.drop)(current);
            }

            current_ptr = next_ptr;
        }
    }
}

/// Background GC thread that performs incremental marking and sweeping
fn background_gc_thread(heap: Weak<Heap>, interval: Duration, c: StopCondition) {
    let mut tracer = Tracer::new();
    while !interval.is_zero() && !c.wait_stopped(interval) {
        let Some(heap) = heap.upgrade() else {
            return;
        };
        // Check if we should start a collection
        if heap.should_collect() && heap.try_start_marking() {
            // STW pause: scan roots
            heap.do_mark_roots(&mut tracer);

            // Incremental marking phase
            let mut stopped = false;
            loop {
                if c.is_stopped() {
                    // Complete the cycle instead of abandoning it: an aborted
                    // cycle would leave gray/black objects and stale entries
                    // in the gray queue that a later cycle could trace after
                    // they were freed.
                    heap.finish_marking(&mut tracer);
                    stopped = true;
                    break;
                }

                let work_done =
                    heap.do_mark_with_tracer(&mut tracer, heap.options.incremental_work_budget);
                if work_done == 0 && heap.try_finish_marking() {
                    break;
                }
                // Yield to allow mutators to make progress
                std::thread::yield_now();
            }

            // Sweeping phase and finish
            heap.sweep_and_finish();
            if stopped {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_rooted_or_allocated_during_marking_are_shaded() {
        let heap = Heap::off();
        let unrooted = heap.allocate(1).as_ptr();
        assert!(heap.try_start_marking());
        heap.do_mark_roots(&mut Tracer::new());

        let header = unsafe { unrooted.header_nonnull().as_ref() };
        assert!(header.state.is_white());
        let rooted = unsafe { unrooted.root_in(&heap) };
        assert!(!header.state.is_white(), "root() during marking must shade");

        let fresh = heap.allocate(2);
        let fresh_header = unsafe { fresh.as_ptr().header_nonnull().as_ref() };
        assert!(!fresh_header.state.is_white(), "allocation during marking must shade");

        drop(rooted);
        heap.test_finish_cycle();
        assert_eq!(*fresh, 2);
    }

    #[test]
    fn stopping_background_gc_completes_cycle() {
        // Probabilistic: stops the background thread while it is likely in the
        // middle of incremental marking (budget 1 makes marking slow).
        const N: usize = if cfg!(miri) { 50 } else { 2000 };
        let heap = Heap::with_options(GcOptions {
            collection_interval: Duration::from_millis(1),
            incremental_work_budget: 1,
            min_threshold_bytes: 1,
            ..GcOptions::DEFAULT
        });
        let roots: Vec<_> = (0..N).map(|i| heap.allocate(vec![i; 4])).collect();
        for round in 0..20 {
            // Garbage pushes the heap over the threshold so a new cycle starts
            for i in 0..N {
                drop(heap.allocate(i));
            }
            heap.start_background_collection();
            std::thread::sleep(Duration::from_micros(1000 + 100 * round));
            heap.stop_background_collection();
            assert_eq!(GcPhase::from(heap.phase.load(Ordering::Acquire)), GcPhase::Idle);
            assert!(heap.gray_queue.lock().items.is_empty(), "stale gray queue entries");
        }
        for (i, r) in roots.iter().enumerate() {
            assert_eq!(r[0], i);
        }
    }
}
