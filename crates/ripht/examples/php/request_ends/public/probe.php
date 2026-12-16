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
$lock = fopen("{$dir}/ledger.lock", 'c');

echo json_encode(
    [
        'output_buffers' => ob_get_level(),
        'write_lock' => $writeLock,
        'flock' => flock($lock, LOCK_EX | LOCK_NB),
        'persistent_in_transaction' => $persistent->inTransaction(),
    ],
    JSON_THROW_ON_ERROR,
);
