<?php

declare(strict_types=1);

// C0 smoke: confirm the frozen ripht_* native contract is registered in this engine.

$contract = [
    'ripht_fd_open', 'ripht_fd_socketpair', 'ripht_fd_arm', 'ripht_fd_disarm',
    'ripht_fd_poll', 'ripht_fd_read', 'ripht_fd_write', 'ripht_fd_close',
    'ripht_offload_thread', 'ripht_net_connect', 'ripht_net_connect_result',
    'ripht_reactor_wait', 'ripht_reactor_watch', 'ripht_reactor_unwatch',
    'ripht_reactor_notify', 'ripht_reactor_consume_work', 'ripht_reactor_close',
];
$present = array_values(array_filter($contract, 'function_exists'));

echo json_encode([
    'ok' => count($present) === count($contract),
    'present' => count($present),
    'expected' => count($contract),
    'missing' => array_values(array_diff($contract, $present)),
], JSON_PRETTY_PRINT), "\n";
