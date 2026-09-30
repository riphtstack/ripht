<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * The ONE place the `ripht_process_memory` native is touched (the containment boundary,
 * SURFACE.md § Layering) — the memory sibling of {@see Duplex} and {@see Std}. It reads the
 * resident set size of the whole process and its peak, in bytes, and the Rust heap counters
 * when the host binary installs the counting allocator. Nothing else in the library calls
 * `ripht_process_memory` directly.
 *
 * @internal
 */
final class Memory
{
    private const string UNAVAILABLE = 'rss_unavailable';

    /**
     * The resident set size and its peak, or null when the host registers no memory native
     * or the kernel read failed (`rss_unavailable`). Every other refusal is a
     * {@see ReactorFault}. The three Rust heap counters are null when the native answers
     * without them.
     *
     * @return array{rss: int, peakRss: int, rustUsed: ?int, rustAllocations: ?int, rustAllocatedTotal: ?int}|null
     */
    public function tryRead(): ?array
    {
        if (!function_exists('ripht_process_memory')) {
            return null;
        }
        $result = ripht_process_memory();
        if (($result['ok'] ?? false) === true) {
            return [
                'rss' => $result['rss'],
                'peakRss' => $result['peak_rss'],
                'rustUsed' => $result['rust_used'] ?? null,
                'rustAllocations' => $result['rust_allocations'] ?? null,
                'rustAllocatedTotal' => $result['rust_allocated_total'] ?? null,
            ];
        }
        $reason = $result['reason'] ?? 'unknown';
        if (str_starts_with($reason, self::UNAVAILABLE)) {
            return null;
        }

        throw ReactorFault::refused('process_memory', $reason);
    }
}
