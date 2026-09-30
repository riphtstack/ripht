<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Memory\Snapshot;
use Ripht\Native\Memory as NativeMemory;

/**
 * Process memory facts: the Zend heap, the resident set size, and the Rust heap counters, read
 * together into one {@see Snapshot}. The resident figures and the Rust counters come from the
 * `ripht_process_memory` native and are null on a host without it; the Rust counters are also
 * null when the host binary does not install the counting allocator.
 */
final class Memory
{
    private static ?NativeMemory $native = null;

    /**
     * Read the heap and resident figures now.
     *
     * @throws Native\ReactorFault when the memory native refuses for a reason other than an
     *         unreadable resident size
     */
    public static function snapshot(): Snapshot
    {
        $resident = (self::$native ??= new NativeMemory())->tryRead();

        return new Snapshot(
            heapUsed: memory_get_usage(),
            heapReserved: memory_get_usage(true),
            heapPeakUsed: memory_get_peak_usage(),
            heapPeakReserved: memory_get_peak_usage(true),
            rss: $resident['rss'] ?? null,
            peakRss: $resident['peakRss'] ?? null,
            rustUsed: $resident['rustUsed'] ?? null,
            rustAllocations: $resident['rustAllocations'] ?? null,
            rustAllocatedTotal: $resident['rustAllocatedTotal'] ?? null,
        );
    }
}
