<?php

declare(strict_types=1);

/**
 * C26 (R2, M1) — `ripht_fd_read` allocates at most `READ_CAP` bytes whatever `max` the
 * caller passes. A read of `PHP_INT_MAX` on a socketpair handle with a few bytes pending
 * returns exactly those bytes — a short read, which every caller already loops over —
 * instead of attempting a `PHP_INT_MAX`-byte buffer and killing the process.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c26_fd_read_cap -- --test-threads=1
 *   ./target/debug/run_php php/tests/c26_fd_read_cap.php
 */

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$payload = 'ripht-c26';

$open = ripht_fd_open();
$assert(($open['ok'] ?? false) === true, 'the poller opens');

$pair = ripht_fd_socketpair();
$assert(($pair['ok'] ?? false) === true, 'a socketpair is minted');

$written = ripht_fd_write($pair['write'], $payload);
$assert(($written['written'] ?? null) === strlen($payload), 'the payload is written in one call');

$read = ripht_fd_read($pair['read'], PHP_INT_MAX);
$assert(($read['ok'] ?? false) === true, 'a PHP_INT_MAX read succeeds as a short read');
$assert(($read['data'] ?? null) === $payload, 'the read returns exactly the pending bytes');

ripht_fd_close($pair['read']);
ripht_fd_close($pair['write']);

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
