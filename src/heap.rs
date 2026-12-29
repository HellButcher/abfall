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

/// Send-safe wrapper for raw pointer queue
struct GrayQueue(Vec<NonNull<GcHeader>>);

unsafe impl Send for GrayQueue {}
unsafe impl Sync for GrayQueue {}

impl GrayQueue {
    fn new() -> Self {
        Self(Vec::new())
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
    /// Number of Assist mutators or write-barriers active
    n_busy_marking: std::sync::atomic::AtomicUsize,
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
            n_busy_marking: std::sync::atomic::AtomicUsize::new(0),
        });

        heap.start_background_collection();

        heap
    }

    pub fn allocate<T: Trace + 'static>(&self, data: T) -> GcRoot<T> {
        // Mutator assist: help with marking if enabled
        if self.options.assist_work_budget > 0 && self.check_is_marking_and_increment_busy() {
            self.do_mark_incremental(self.options.assist_work_budget);
            self.decrement_busy_marking();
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
                    Ordering::Release,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                break;
            }
        }

        self.bytes_allocated.fetch_add(size, Ordering::Relaxed);
        self.allocation_count.fetch_add(1, Ordering::Relaxed);

        // Return as GcRoot (already rooted with root_count = 1)
        unsafe { GcRoot::new_from_nonnull(ptr) }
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

    pub fn force_collect(&self) -> usize {
        if !self.try_mark_full() {
            // Already marking or sweeping
            // TODO: wait and start new cycle?
            return self.bytes_allocated();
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
        GcPhase::from(self.phase.load(Ordering::Acquire)) == GcPhase::Marking
    }

    pub fn check_is_marking_and_increment_busy(&self) -> bool {
        self.n_busy_marking.fetch_add(1, Ordering::AcqRel);
        if self.is_marking() {
            true
        } else {
            self.n_busy_marking.fetch_sub(1, Ordering::AcqRel);
            false
        }
    }

    pub fn decrement_busy_marking(&self) {
        self.n_busy_marking.fetch_sub(1, Ordering::AcqRel);
    }

    /// Try to transition to marking phase
    fn try_start_marking(&self) -> bool {
        self.phase
            .compare_exchange(
                GcPhase::Idle as u8,
                GcPhase::Marking as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Transition to sweeping phase
    fn start_sweeping(&self) {
        self.phase.store(GcPhase::Sweeping as u8, Ordering::Release);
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
            self.do_mark_work_full(&mut tracer);
        }
        true
    }

    pub(crate) fn sweep_and_finish(&self) -> usize {
        let live_bytes = self.do_sweep();
        self.update_threshold(live_bytes);
        self.finish_gc();
        live_bytes
    }

    /// Steal work from the shared gray queue into a tracer
    ///
    /// Returns true if work was stolen, false if queue is empty
    fn steal_work(&self, tracer: &mut Tracer, max_items: usize) -> bool {
        let mut gray_queue = self.gray_queue.lock();
        tracer.steal_from(max_items, &mut gray_queue.0)
    }

    /// Merge tracer's local work back to the shared gray queue
    pub(crate) fn merge_work(&self, tracer: &mut Tracer) {
        let mut gray_queue = self.gray_queue.lock();
        tracer.append_to(&mut gray_queue.0);
    }

    /// Process marking work using a tracer
    ///
    /// Steals work, processes it locally, then merges new work back
    fn do_mark_with_tracer(&self, tracer: &mut Tracer, work_budget: usize) -> usize {
        let mut work_done = 0;

        while work_done < work_budget {
            // Try to get work from tracer's local queue first
            let ptr = if let Some(p) = tracer.pop_work() {
                p
            } else {
                // Local queue empty, try to steal from shared queue
                const BATCH_SIZE: usize = 8;
                if !self.steal_work(tracer, BATCH_SIZE) {
                    // No work available anywhere
                    break;
                }
                continue;
            };

            // Process one object
            let header: &GcHeader = unsafe { ptr.as_ref() };
            unsafe {
                (header.vtable.trace)(ptr, tracer);
            }
            header.color.mark_black();

            work_done += 1;
        }

        // Merge any newly discovered work back to shared queue
        if tracer.has_work() {
            self.merge_work(tracer);
        }

        work_done
    }

    /// Perform a bounded amount of incremental marking work
    ///
    /// Returns true if marking is complete, false if more work remains
    fn do_mark_incremental(&self, work_budget: usize) -> bool {
        let mut tracer = Tracer::new();
        let work_done = self.do_mark_with_tracer(&mut tracer, work_budget);

        // If we did no work, marking is complete
        work_done == 0
    }

    fn yield_once_if_marking_busy(&self) -> bool {
        if self.n_busy_marking.load(Ordering::Acquire) > 0 {
            std::thread::yield_now();
            true
        } else {
            false
        }
    }

    fn do_mark_work_full(&self, tracer: &mut Tracer) {
        // Process until all work is complete
        while self.do_mark_with_tracer(tracer, self.options.incremental_work_budget) > 0
            || self.yield_once_if_marking_busy()
        {
            // Keep going until no more work
        }
    }

    fn do_mark_roots(&self, tracer: &mut Tracer) {
        // Walk the linked list to find roots
        let mut current_ptr = self.head.load(Ordering::Acquire);
        while let Some(current) = NonNull::new(current_ptr) {
            let header: &GcHeader = unsafe { current.as_ref() };
            let next_ptr: *mut GcHeader = header.next.load(Ordering::Acquire);
            if header.is_root() {
                unsafe { tracer.mark_header(current) };
            }
            current_ptr = next_ptr;
        }

        // Merge roots into shared gray queue
        self.merge_work(tracer);
    }

    fn do_sweep(&self) -> usize {
        self.start_sweeping();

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
                header.color.reset_white();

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
                    heap.do_mark_work_full(&mut tracer);
                    stopped = true;
                    break;
                }

                let marking_complete =
                    heap.do_mark_incremental(heap.options.incremental_work_budget);
                if marking_complete {
                    if !heap.yield_once_if_marking_busy() {
                        break;
                    }
                } else {
                    // Yield to allow mutators to make progress
                    std::thread::yield_now();
                }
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
            assert!(heap.gray_queue.lock().0.is_empty(), "stale gray queue entries");
        }
        for (i, r) in roots.iter().enumerate() {
            assert_eq!(r[0], i);
        }
    }
}
