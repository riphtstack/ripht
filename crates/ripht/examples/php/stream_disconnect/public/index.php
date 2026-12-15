<?php

declare(strict_types=1);

const EVENTS = 300;

function ledger(string $dir): PDO
{
    return new PDO("sqlite:{$dir}/ledger.sqlite", options: [
        PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
        PDO::ATTR_TIMEOUT => 0,
    ]);
}

function stream(string $dir): void
{
    $steps = [];
    register_shutdown_function(static function () use ($dir, &$steps): void {
        file_put_contents("{$dir}/stream.json", json_encode([
            'pid' => getmypid(),
            'steps' => $steps,
            'events' => EVENTS,
            'aborted' => connection_aborted(),
        ], JSON_THROW_ON_ERROR));
    });

    $ledger = ledger($dir);
    $ledger->exec('CREATE TABLE IF NOT EXISTS orders (vendor TEXT NOT NULL)');
    $ledger->exec('BEGIN IMMEDIATE');
    $ledger->exec("INSERT INTO orders VALUES ('Cedar Cable')");

    $lock = fopen("{$dir}/orders.lock", 'c');
    flock($lock, LOCK_EX);

    while (ob_get_level() > 0) {
        ob_end_flush();
    }
    header('Content-Type: text/event-stream');
    header('Cache-Control: no-cache');

    for ($step = 1; $step <= EVENTS; $step++) {
        echo "id: {$step}\ndata: Cedar Cable order {$step}\n\n";
        flush();
        $steps[] = $step;
        usleep(100_000);
    }
}

function probe(string $dir): void
{
    try {
        $ledger = ledger($dir);
        $ledger->exec('BEGIN IMMEDIATE');
        $ledger->exec('ROLLBACK');
        $writeLock = 'free';
    } catch (PDOException $error) {
        $writeLock = $error->getMessage();
    }
    $lock = fopen("{$dir}/orders.lock", 'c');

    header('Content-Type: application/json');
    echo json_encode([
        'pid' => getmypid(),
        'write_lock' => $writeLock,
        'flock' => flock($lock, LOCK_EX | LOCK_NB),
    ], JSON_THROW_ON_ERROR);
}

match (parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH)) {
    '/stream' => stream($_GET['dir']),
    '/probe' => probe($_GET['dir']),
};
