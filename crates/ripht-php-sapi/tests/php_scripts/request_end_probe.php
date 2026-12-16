<?php

declare(strict_types=1);

$dir = $_GET['dir'];

$ledger = new PDO("sqlite:{$dir}/cedar.sqlite", options: [PDO::ATTR_TIMEOUT => 0]);

try {
    $ledger->exec('BEGIN IMMEDIATE');
    $ledger->exec('ROLLBACK');
    $writeLock = 'free';
} catch (PDOException $error) {
    $writeLock = $error->getMessage();
}

$persistent = new PDO("sqlite:{$dir}/pine.sqlite", options: [PDO::ATTR_PERSISTENT => true]);
$markerTable = "SELECT count(*) FROM sqlite_temp_master WHERE name = 'connection_marker'";
$lock = fopen("{$dir}/lock", 'c');

echo json_encode(
    [
        'pid' => getmypid(),
        'output_buffers' => ob_get_level(),
        'write_lock' => $writeLock,
        'cedar_rows' => $ledger->query('SELECT count(*) FROM ledger')->fetchColumn(),
        'flock' => flock($lock, LOCK_EX | LOCK_NB),
        'persistent_in_transaction' => $persistent->inTransaction(),
        'persistent_reused' => $persistent->query($markerTable)->fetchColumn() === 1,
        'pine_rows' => $persistent->query('SELECT count(*) FROM ledger')->fetchColumn(),
    ],
    JSON_THROW_ON_ERROR,
);
