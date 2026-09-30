<?php

declare(strict_types=1);

namespace Ripht\Memory;

/**
 * One reading of the process's memory, in bytes: the Zend heap PHP allocates from and the
 * resident set size of the whole process.
 *
 * - `heapUsed` is `memory_get_usage()`: the bytes live PHP values occupy.
 * - `heapReserved` is `memory_get_usage(true)`: every 2 MiB chunk the heap holds, live or
 *   cached for reuse, plus every huge block (an allocation too large for a chunk's pages gets
 *   its own mapping). The live and cached chunks are not separable from PHP, so a drop in
 *   `heapUsed` need not show here.
 * - `gc_mem_caches()` releases cached chunks, but the heap may keep an emptied chunk cached
 *   again, so `heapReserved` need not drop after it.
 * - `heapPeakUsed` and `heapPeakReserved` are the high-water marks of the two, since process
 *   start or the last `memory_reset_peak_usage()`.
 * - `rss` and `peakRss` cover the whole process — the heap, the Rust host, loaded libraries,
 *   and thread stacks — and are null when the host registers no memory native or the kernel
 *   read failed. `peakRss` is at least `rss`.
 * - `rustUsed`, `rustAllocations`, and `rustAllocatedTotal` count the Rust heap: the bytes and
 *   the number of Rust allocations not yet freed, and the bytes handed out since process
 *   start (never decreasing). They are null unless the host binary installs Ripht's counting
 *   allocator; `bin/ripht` does. PHP's heap and C libraries' `malloc` stay outside them.
 *
 * Chunk-level facts (how many chunks are live and how many cached) are private to the Zend
 * allocator; reading them would need an allocator Ripht owns, so they are not exposed.
 */
final class Snapshot
{
    public function __construct(
        private(set) int $heapUsed,
        private(set) int $heapReserved,
        private(set) int $heapPeakUsed,
        private(set) int $heapPeakReserved,
        private(set) ?int $rss,
        private(set) ?int $peakRss,
        private(set) ?int $rustUsed = null,
        private(set) ?int $rustAllocations = null,
        private(set) ?int $rustAllocatedTotal = null,
    ) {}
}
