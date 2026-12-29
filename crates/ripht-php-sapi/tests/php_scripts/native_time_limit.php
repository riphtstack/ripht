<?php

declare(strict_types=1);

$before = ripht_time_remaining_us();
usleep(300000);
$after_sleep = ripht_time_remaining_us();
set_time_limit(5);
$after_raise = ripht_time_remaining_us();

echo json_encode([
    'before' => $before,
    'after_sleep' => $after_sleep,
    'after_raise' => $after_raise,
], JSON_THROW_ON_ERROR);
