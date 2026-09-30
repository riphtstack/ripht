//! Measure what `CountingAllocator` adds to one allocation and its release.
//!
//! Each round allocates and frees one block through `System` directly and through a
//! `CountingAllocator<System>`, for 16 B, 256 B, and 4 KiB blocks, on one thread and
//! then on four threads at once (each thread counts in its own shard). It prints
//! the median of the rounds in nanoseconds per alloc+dealloc pair.
//!
//! Run from the workspace root:
//! `cargo run -p ripht --example alloc_overhead --no-default-features --release --locked --offline`

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::thread;
use std::time::Instant;

use ripht::alloc::CountingAllocator;

const PAIRS_PER_ROUND: u32 = 2_000_000;
const ROUNDS: usize = 9;
const SIZES: [usize; 3] = [16, 256, 4096];
const THREADS: [usize; 2] = [1, 4];

static COUNTING: CountingAllocator<System> = CountingAllocator::new(System);

/// Nanoseconds per alloc+dealloc pair over one round, measured on each of `threads`
/// threads and averaged across them.
fn round(allocator: &'static (dyn GlobalAlloc + Sync), size: usize, threads: usize) -> f64 {
    let layout = Layout::from_size_align(size, 8).expect("layout");
    let per_thread: Vec<f64> = thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(move || {
                    let started = Instant::now();
                    for _ in 0..PAIRS_PER_ROUND {
                        // SAFETY: `layout` has a nonzero size; the block is freed once,
                        // with the same layout, by the allocator that returned it.
                        unsafe {
                            let block = allocator.alloc(layout);
                            assert!(!block.is_null());
                            black_box(block).write(1);
                            allocator.dealloc(block, layout);
                        }
                    }
                    started.elapsed().as_nanos() as f64 / f64::from(PAIRS_PER_ROUND)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("bench thread"))
            .collect()
    });
    per_thread.iter().sum::<f64>() / per_thread.len() as f64
}

fn median(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn main() {
    println!("threads  size     System ns  Counting ns  delta ns");
    for threads in THREADS {
        for size in SIZES {
            let mut system = Vec::with_capacity(ROUNDS);
            let mut counting = Vec::with_capacity(ROUNDS);
            for _ in 0..ROUNDS {
                system.push(round(&System, size, threads));
                counting.push(round(&COUNTING, size, threads));
            }
            let system = median(system);
            let counting = median(counting);
            println!(
                "{threads:>7}  {size:>5} B  {system:>9.2}  {counting:>11.2}  {:>8.2}",
                counting - system
            );
        }
    }
}
