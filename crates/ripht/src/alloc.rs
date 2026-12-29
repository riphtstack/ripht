//! Optional Rust heap counters reported alongside PHP's `ripht_process_memory`.
//!
//! Because only the top-level binary crate can declare `#[global_allocator]`,
//! Ripht cannot measure Rust heap allocations automatically. Wrap your
//! binary's allocator in [`CountingAllocator`] so [`counters`] (and PHP's
//! `ripht_process_memory()` when using the runtime floor) can report live Rust
//! heap bytes, live allocation count, and cumulative bytes allocated:
//!
//! ```rust
//! use std::alloc::System;
//!
//! use ripht::alloc::{CountingAllocator, counters};
//!
//! #[global_allocator]
//! static ALLOCATOR: CountingAllocator<System> = CountingAllocator::new(System);
//!
//! fn main() {
//!     let args: Vec<String> = std::env::args().collect();
//!     let rust_heap = counters().expect("the wrapper is installed");
//!     assert!(rust_heap.live_allocations >= args.len());
//!     assert!(rust_heap.total_allocated >= rust_heap.live_bytes as u64);
//! }
//! ```
//!
//! # How accounting works
//!
//! Every call delegates to the inner allocator first and updates three relaxed
//! atomic counters only when the inner call succeeds:
//!
//! ```text
//!               live_bytes          live_allocations   total_allocated
//! alloc         + size              + 1                + size
//! alloc_zeroed  + size              + 1                + size
//! realloc       + new - old         unchanged          + new
//! dealloc       - size              - 1                unchanged
//! ```
//!
//! Counters are split across 16 cache-line-aligned shards (128 bytes each),
//! with each thread pinned to one shard on its first allocation to minimize
//! contention. Freeing a block on a different thread subtracts from the freeing
//! thread's shard, so individual shards may go negative while their sum stays
//! accurate.
//!
//! [`counters`] sums all shards without taking a lock or allocating. Because
//! shard loads are not globally atomic, concurrent reads clamp the summed
//! snapshot to invariants that always hold (`live_bytes >= 0`,
//! `live_allocations >= 0`, `total_allocated >= live_bytes`).
//!
//! [`counters`] returns `None` until the wrapper has served at least one
//! allocation (including in any binary that does not install
//! [`CountingAllocator`]). On Linux and macOS, the Rust runtime allocates while
//! starting the main thread so `counters()` returns `Some` from the start of
//! `main`; on Windows, it returns `Some` as soon as the program performs its
//! first heap allocation.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, AtomicU64, AtomicUsize, Ordering};

/// A `#[global_allocator]` wrapper that counts live and cumulative Rust heap
/// allocations.
///
/// Install it in your binary crate as shown in the [module documentation](self).
/// Every Rust allocation passes through it; PHP's own Zend heap and direct C
/// `malloc` allocations stay outside these counters.
#[derive(Debug)]
pub struct CountingAllocator<A> {
    inner: A,
}

impl<A> CountingAllocator<A> {
    /// Wraps `inner`, forwarding every allocation, reallocation, and
    /// deallocation directly to it.
    pub const fn new(inner: A) -> Self {
        Self { inner }
    }
}

// SAFETY: every method forwards the caller's arguments to the inner allocator unchanged
// and returns its result unchanged, so the wrapper upholds exactly the contract the
// inner allocator does. The counter updates touch only atomics in a static and one
// thread-local `Cell<usize>`, never allocate (see `shard_index`), and cannot unwind.
unsafe impl<A: GlobalAlloc> GlobalAlloc for CountingAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's `alloc` contract is forwarded unchanged.
        let block = unsafe { self.inner.alloc(layout) };
        if !block.is_null() {
            PROCESS.allocated(shard_index(), layout.size());
        }
        block
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's `alloc_zeroed` contract is forwarded unchanged.
        let block = unsafe { self.inner.alloc_zeroed(layout) };
        if !block.is_null() {
            PROCESS.allocated(shard_index(), layout.size());
        }
        block
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's `dealloc` contract is forwarded unchanged; `ptr` came
        // from this allocator, which means from the inner one.
        unsafe { self.inner.dealloc(ptr, layout) };
        PROCESS.freed(shard_index(), layout.size());
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's `realloc` contract is forwarded unchanged.
        let block = unsafe { self.inner.realloc(ptr, layout, new_size) };
        if !block.is_null() {
            PROCESS.resized(shard_index(), layout.size(), new_size);
        }
        block
    }
}

/// A point-in-time snapshot of Rust heap usage recorded by [`CountingAllocator`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AllocCounters {
    /// Requested bytes across allocations that have not yet been freed.
    pub live_bytes: usize,
    /// Number of allocations not yet freed (`realloc` leaves this count unchanged).
    pub live_allocations: usize,
    /// Monotonically increasing total bytes returned by `alloc`, `alloc_zeroed`,
    /// and `realloc` (counting each `realloc`'s new size) since process start.
    pub total_allocated: u64,
}

/// Reads the current Rust heap counters, or `None` if [`CountingAllocator`] is
/// not installed (or has not yet served an allocation).
///
/// Lock-free and allocation-free.
#[must_use]
pub fn counters() -> Option<AllocCounters> {
    PROCESS.read()
}

/// The process-wide counters every [`CountingAllocator`] updates.
/// It mirrors the process's one heap, which `#[global_allocator]` reaches without context.
static PROCESS: Counters = Counters::new();

/// How many shards the counters are split into. A power of two, so reducing an index
/// is a mask and indexing needs no bounds check.
const SHARDS: usize = 16;
const _: () = assert!(SHARDS.is_power_of_two());

/// The shard index the next thread to allocate is assigned, before reduction.
/// It mirrors the process's one heap.
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

/// A thread's index before its first allocation.
const UNASSIGNED: usize = usize::MAX;

// A thread's shard of the counters; it mirrors the process's one heap.
std::thread_local! {
    static SHARD: Cell<usize> = const { Cell::new(UNASSIGNED) };
}

/// This thread's shard, assigned round-robin on its first call.
///
/// The allocator may read a thread local without re-entering itself: std performs any
/// allocation thread-local storage needs "directly through `System`, allowing the
/// global allocator to make use of thread local storage" (`std/src/thread/local.rs`,
/// `LocalKey` docs, § Initialization and Destruction). A `const`-initialized value that
/// does not need dropping is also the form that "does not need to track any additional
/// state" (the `thread_local!` docs): nothing is lazily initialized and no destructor is
/// registered. `tests/alloc_counters_installed.rs` checks the allocator is never
/// re-entered. A thread whose storage is unavailable falls back to shard 0.
fn shard_index() -> usize {
    SHARD
        .try_with(|shard| {
            let index = shard.get();
            if index != UNASSIGNED {
                return index;
            }
            let index = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) % SHARDS;
            shard.set(index);
            index
        })
        .unwrap_or(0)
}

/// One shard's counters, alone on a 128-byte line, which covers the 64-byte lines of
/// x86-64 and the 128-byte lines of Apple silicon.
#[derive(Debug)]
#[repr(align(128))]
struct Shard {
    live_bytes: AtomicIsize,
    live_allocations: AtomicIsize,
    total_allocated: AtomicU64,
}

impl Shard {
    const fn new() -> Self {
        Self {
            live_bytes: AtomicIsize::new(0),
            live_allocations: AtomicIsize::new(0),
            total_allocated: AtomicU64::new(0),
        }
    }
}

/// The counters, sharded; see the [module docs](self).
#[derive(Debug)]
struct Counters {
    shards: [Shard; SHARDS],
}

impl Counters {
    const fn new() -> Self {
        Self {
            shards: [const { Shard::new() }; SHARDS],
        }
    }

    // `Layout` caps every size at `isize::MAX`, so each cast below is lossless. The
    // atomic adds wrap, and the reader's wrapping sum undoes any wrap.
    fn allocated(&self, shard: usize, size: usize) {
        let shard = &self.shards[shard % SHARDS];
        shard
            .total_allocated
            .fetch_add(size as u64, Ordering::Relaxed);
        shard.live_bytes.fetch_add(size as isize, Ordering::Relaxed);
        shard.live_allocations.fetch_add(1, Ordering::Relaxed);
    }

    fn freed(&self, shard: usize, size: usize) {
        let shard = &self.shards[shard % SHARDS];
        shard.live_bytes.fetch_sub(size as isize, Ordering::Relaxed);
        shard.live_allocations.fetch_sub(1, Ordering::Relaxed);
    }

    fn resized(&self, shard: usize, old_size: usize, new_size: usize) {
        let shard = &self.shards[shard % SHARDS];
        shard
            .total_allocated
            .fetch_add(new_size as u64, Ordering::Relaxed);
        shard.live_bytes.fetch_add(
            (new_size as isize).wrapping_sub(old_size as isize),
            Ordering::Relaxed,
        );
    }

    fn read(&self) -> Option<AllocCounters> {
        let mut live_bytes: isize = 0;
        let mut live_allocations: isize = 0;
        let mut total_allocated: u64 = 0;
        for shard in &self.shards {
            live_bytes = live_bytes.wrapping_add(shard.live_bytes.load(Ordering::Relaxed));
            live_allocations =
                live_allocations.wrapping_add(shard.live_allocations.load(Ordering::Relaxed));
            total_allocated =
                total_allocated.wrapping_add(shard.total_allocated.load(Ordering::Relaxed));
        }
        if total_allocated == 0 {
            return None;
        }

        // A sum can pair one shard's newer figure with another's older one: a free
        // counted before the allocation it undoes, or a live byte counted before its
        // total. Every true instant has live figures of at least zero and a total of at
        // least the live bytes, so a torn reading is clamped to that.
        let live_bytes = live_bytes.max(0) as usize;
        Some(AllocCounters {
            live_bytes,
            live_allocations: live_allocations.max(0) as usize,
            total_allocated: total_allocated.max(live_bytes as u64),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::Ordering;
    use std::thread;

    use super::{AllocCounters, Counters, SHARDS, shard_index};

    /// The wrapper's arithmetic against counters of its own, so a test process whose
    /// global allocator is not the wrapper checks it without touching the static. Each
    /// call names the shard it counts in, standing in for the calling thread's.
    struct Counting {
        counters: Counters,
    }

    impl Counting {
        fn new() -> Self {
            Self {
                counters: Counters::new(),
            }
        }

        fn alloc(&self, shard: usize, layout: Layout) -> *mut u8 {
            // SAFETY: every layout these tests pass has a nonzero size.
            let block = unsafe { System.alloc(layout) };
            assert!(!block.is_null());
            self.counters.allocated(shard, layout.size());
            block
        }

        fn alloc_zeroed(&self, shard: usize, layout: Layout) -> *mut u8 {
            // SAFETY: every layout these tests pass has a nonzero size.
            let block = unsafe { System.alloc_zeroed(layout) };
            assert!(!block.is_null());
            self.counters.allocated(shard, layout.size());
            block
        }

        fn realloc(
            &self,
            shard: usize,
            block: *mut u8,
            layout: Layout,
            new_size: usize,
        ) -> *mut u8 {
            // SAFETY: `block` came from `System` with `layout`, and `new_size` is nonzero.
            let moved = unsafe { System.realloc(block, layout, new_size) };
            assert!(!moved.is_null());
            self.counters.resized(shard, layout.size(), new_size);
            moved
        }

        fn dealloc(&self, shard: usize, block: *mut u8, layout: Layout) {
            // SAFETY: `block` came from `System` with `layout` and is freed once.
            unsafe { System.dealloc(block, layout) };
            self.counters.freed(shard, layout.size());
        }

        fn read(&self) -> AllocCounters {
            self.counters.read().expect("counters after an allocation")
        }
    }

    fn reading(live_bytes: usize, live_allocations: usize, total_allocated: u64) -> AllocCounters {
        AllocCounters {
            live_bytes,
            live_allocations,
            total_allocated,
        }
    }

    fn layout(size: usize) -> Layout {
        Layout::from_size_align(size, 8).expect("layout")
    }

    #[test]
    fn no_allocation_yet_reads_none() {
        assert_eq!(Counters::new().read(), None);
    }

    #[test]
    fn alloc_and_dealloc_move_the_live_figures_and_only_raise_the_total() {
        let counting = Counting::new();

        let small = counting.alloc(0, layout(16));
        let large = counting.alloc_zeroed(0, layout(4096));
        assert_eq!(counting.read(), reading(4112, 2, 4112));

        counting.dealloc(0, small, layout(16));
        assert_eq!(counting.read(), reading(4096, 1, 4112));

        counting.dealloc(0, large, layout(4096));
        assert_eq!(counting.read(), reading(0, 0, 4112));
    }

    #[test]
    fn realloc_moves_live_bytes_by_the_delta_and_adds_the_new_size_to_the_total() {
        let counting = Counting::new();

        let block = counting.alloc(0, layout(256));
        let grown = counting.realloc(0, block, layout(256), 1024);
        assert_eq!(counting.read(), reading(1024, 1, 256 + 1024));

        let shrunk = counting.realloc(0, grown, layout(1024), 64);
        assert_eq!(counting.read(), reading(64, 1, 256 + 1024 + 64));

        counting.dealloc(0, shrunk, layout(64));
        assert_eq!(counting.read(), reading(0, 0, 256 + 1024 + 64));
    }

    #[test]
    fn a_block_freed_and_resized_in_other_shards_sums_to_the_same_figures() {
        let counting = Counting::new();

        let block = counting.alloc(3, layout(256));
        let grown = counting.realloc(7, block, layout(256), 1024);
        assert_eq!(counting.read(), reading(1024, 1, 256 + 1024));

        counting.dealloc(11, grown, layout(1024));
        assert_eq!(counting.read(), reading(0, 0, 256 + 1024));
        assert_eq!(
            counting.counters.shards[11]
                .live_bytes
                .load(Ordering::Relaxed),
            -1024
        );
        assert_eq!(
            counting.counters.shards[11]
                .live_allocations
                .load(Ordering::Relaxed),
            -1
        );
    }

    #[test]
    fn a_torn_sum_is_clamped_to_what_is_true_at_every_instant() {
        let counters = Counters::new();

        // A free counted before the allocation it undoes, beside another live block.
        counters.allocated(1, 16);
        counters.freed(2, 4096);
        assert_eq!(counters.read(), Some(reading(0, 0, 16)));

        // A live byte counted before its total.
        let counters = Counters::new();
        counters.allocated(1, 16);
        counters.shards[2]
            .live_bytes
            .fetch_add(4096, Ordering::Relaxed);
        assert_eq!(counters.read(), Some(reading(4112, 1, 4112)));
    }

    #[test]
    fn a_thread_keeps_one_shard_and_every_shard_is_in_range() {
        let first = shard_index();
        assert!(first < SHARDS);
        assert_eq!(shard_index(), first);

        let others: Vec<usize> = (0..SHARDS)
            .map(|_| thread::spawn(shard_index).join().expect("thread"))
            .collect();
        assert!(others.iter().all(|index| *index < SHARDS), "{others:?}");
    }

    #[test]
    fn the_shards_sit_on_separate_128_byte_lines() {
        assert_eq!(align_of::<super::Shard>(), 128);
        assert_eq!(size_of::<super::Shard>(), 128);
    }

    #[test]
    fn the_process_counters_read_none_without_the_wrapper() {
        assert_eq!(super::counters(), None);
    }
}
