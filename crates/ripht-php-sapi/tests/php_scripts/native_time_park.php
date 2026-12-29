<?php

declare(strict_types=1);

$before = ripht_time_remaining_us();
$slept_ms = ripht_time_park(10000);
$after = ripht_time_remaining_us();

echo json_encode([
    'before' => $before,
    'slept_ms' => $slept_ms,
    'after' => $after,
], JSON_THROW_ON_ERROR);
