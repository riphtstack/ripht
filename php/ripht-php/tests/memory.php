<?php

declare(strict_types=1);

/**
 * Process memory facts: `Ripht\Memory::snapshot()` reads the Zend heap through
 * `memory_get_usage()` / `memory_get_peak_usage()` and the process resident set size through
 * the `ripht_process_memory` native. Reserved heap covers used heap, each peak covers its
 * current value, an 8 MiB string held in a variable raises used heap by at least 8 MiB, and
 * under `ripht run` the resident size and its peak are present with the peak covering it.
 * `bin/ripht` installs the counting allocator, so the Rust heap counters are present too:
 * live bytes are positive and the bytes allocated since start cover them.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/memory.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Memory;
use Ripht\Memory\Snapshot;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};
$results = [];

$facts = static fn (Snapshot $snapshot): array => [
    'heapUsed' => $snapshot->heapUsed,
    'heapReserved' => $snapshot->heapReserved,
    'heapPeakUsed' => $snapshot->heapPeakUsed,
    'heapPeakReserved' => $snapshot->heapPeakReserved,
    'rss' => $snapshot->rss,
    'peakRss' => $snapshot->peakRss,
    'rustUsed' => $snapshot->rustUsed,
    'rustAllocations' => $snapshot->rustAllocations,
    'rustAllocatedTotal' => $snapshot->rustAllocatedTotal,
];

/** Reserved covers used, and each peak covers its current value. */
$first = Memory::snapshot();
$results['first'] = $facts($first);
$assert($first->heapReserved >= $first->heapUsed, 'heapReserved >= heapUsed');
$assert($first->heapPeakUsed >= $first->heapUsed, 'heapPeakUsed >= heapUsed');
$assert($first->heapPeakReserved >= $first->heapReserved, 'heapPeakReserved >= heapReserved');

/** An 8 MiB string held in a variable raises used heap by at least 8 MiB. */
$held = str_repeat('x', 8 << 20);
$second = Memory::snapshot();
$results['held'] = $facts($second);
$results['heapUsedDelta'] = $second->heapUsed - $first->heapUsed;
$assert($second->heapUsed - $first->heapUsed >= 8 << 20, 'an 8 MiB string raises heapUsed by at least 8 MiB');
$assert($second->heapReserved >= $second->heapUsed, 'heapReserved >= heapUsed while the string is held');
$assert(strlen($held) === 8 << 20, 'the held string is 8 MiB');

/** `ripht run` registers the floor, so the resident size and its peak are present. */
$assert($second->rss !== null, 'rss is present under ripht run');
$assert($second->peakRss !== null, 'peakRss is present under ripht run');
$assert(
    $second->rss !== null && $second->peakRss !== null && $second->peakRss >= $second->rss,
    'peakRss >= rss',
);
$assert($second->rss === null || $second->rss > 0, 'rss is positive');

/** `bin/ripht` installs the counting allocator, so the Rust heap counters are present. */
$assert(is_int($second->rustUsed), 'rustUsed is an int under ripht run');
$assert(is_int($second->rustAllocations), 'rustAllocations is an int under ripht run');
$assert(is_int($second->rustAllocatedTotal), 'rustAllocatedTotal is an int under ripht run');
$assert($second->rustUsed !== null && $second->rustUsed > 0, 'rustUsed is positive');
$assert(
    $second->rustUsed !== null && $second->rustAllocatedTotal !== null
        && $second->rustAllocatedTotal >= $second->rustUsed,
    'rustAllocatedTotal >= rustUsed',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures, 'results' => $results], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
