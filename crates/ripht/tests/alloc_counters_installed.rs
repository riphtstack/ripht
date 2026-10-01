//! A binary that installs `CountingAllocator` reads `Some` counters from the first
//! statement of `main` on Linux and macOS: the Rust runtime allocates before `main`
//! runs, and that first counted allocation is what makes the counters readable.
//! Windows starts the main thread without allocating, so there `main` allocates once
//! and holds it before the first reading.
//!
//! This target runs without the libtest harness so its `main` is the program's `main`;
//! a harness test body runs only after the harness has allocated, which would prove nothing.
//!
//! The wrapper is installed inside `Reentry`, which records any allocator call made
//! while another is still running on the same thread. Choosing a thread's shard reads
//! a thread local; if that read ever allocated, the allocation would come back through
//! the global allocator and `Reentry` would record it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use ripht::alloc::{CountingAllocator, counters};

#[global_allocator]
static ALLOCATOR: Reentry = Reentry(CountingAllocator::new(System));

static REENTERED: AtomicBool = AtomicBool::new(false);

std::thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

struct Reentry(CountingAllocator<System>);

impl Reentry {
    fn run<T>(&self, call: impl FnOnce(&CountingAllocator<System>) -> T) -> T {
        let _ = DEPTH.try_with(|depth| {
            if depth.get() > 0 {
                REENTERED.store(true, Ordering::Relaxed);
            }
            depth.set(depth.get() + 1);
        });
        let result = call(&self.0);
        let _ = DEPTH.try_with(|depth| depth.set(depth.get() - 1));
        result
    }
}

// SAFETY: every method forwards to `CountingAllocator<System>` unchanged; the depth
// bookkeeping touches only a const-initialized thread-local `Cell` and an atomic.
unsafe impl GlobalAlloc for Reentry {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's `alloc` contract is forwarded unchanged.
        self.run(|inner| unsafe { inner.alloc(layout) })
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's `alloc_zeroed` contract is forwarded unchanged.
        self.run(|inner| unsafe { inner.alloc_zeroed(layout) })
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's `dealloc` contract is forwarded unchanged.
        self.run(|inner| unsafe { inner.dealloc(ptr, layout) });
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's `realloc` contract is forwarded unchanged.
        self.run(|inner| unsafe { inner.realloc(ptr, layout, new_size) })
    }
}

fn main() {
    #[cfg(windows)]
    let _first = black_box(Box::new(0_u8));
    let at_entry = counters();

    let at_entry = at_entry.expect("counters are readable from the first statement of main");
    assert!(at_entry.live_allocations > 0, "{at_entry:?}");
    assert!(at_entry.live_bytes > 0, "{at_entry:?}");
    assert!(
        at_entry.total_allocated >= at_entry.live_bytes as u64,
        "{at_entry:?}"
    );

    let block = black_box(vec![0_u8; 1 << 20]);
    let holding = counters().expect("counters while a block is held");
    assert!(
        holding.live_bytes >= at_entry.live_bytes + (1 << 20),
        "{at_entry:?} -> {holding:?}"
    );
    assert!(
        holding.total_allocated >= at_entry.total_allocated + (1 << 20),
        "{at_entry:?} -> {holding:?}"
    );

    // Blocks allocated on fresh threads, each choosing its shard on its first
    // allocation, and freed here on the main thread's shard.
    let from_threads: Vec<Vec<u8>> = (0..32)
        .map(|_| {
            thread::spawn(|| black_box(vec![1_u8; 4096]))
                .join()
                .expect("allocating thread")
        })
        .collect();
    drop(from_threads);
    drop(block);

    let released = counters().expect("counters after the blocks are freed");
    assert!(
        released.live_bytes + (1 << 20) <= holding.live_bytes,
        "{holding:?} -> {released:?}"
    );
    assert!(
        released.total_allocated >= holding.total_allocated + 32 * 4096,
        "{holding:?} -> {released:?}"
    );
    assert!(
        !REENTERED.load(Ordering::Relaxed),
        "an allocator call re-entered the global allocator"
    );

    println!("alloc_counters_installed: ok, at entry {at_entry:?}");
}
