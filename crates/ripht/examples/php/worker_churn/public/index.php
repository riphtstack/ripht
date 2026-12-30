<?php

declare(strict_types=1);

function record(string $dir, string $event): void
{
    file_put_contents("{$dir}/ledger.log", "{$event}\n", FILE_APPEND);
}

final class Receipt
{
    public function __construct(private string $dir, private string $id)
    {
        record($dir, "ctor {$id}");
    }

    public function __destruct()
    {
        record($this->dir, "dtor {$this->id}");
    }
}

function pine(string $dir): PDO
{
    return new PDO("sqlite:{$dir}/pine.sqlite", options: [PDO::ATTR_PERSISTENT => true]);
}

function exhaustMemory(): never
{
    ini_set('memory_limit', '32M');
    $hoard = [];

    while (true) {
        $hoard[] = str_repeat('x', 1 << 20);
    }
}

function redeclareBuiltin(): void
{
    function strlen(): int
    {
        return 0;
    }
}

function stream(): void
{
    while (ob_get_level() > 0) {
        ob_end_flush();
    }
    header('Content-Type: text/event-stream');

    for ($event = 1; $event <= 100; $event++) {
        echo "id: {$event}\ndata: Cedar Cable order {$event}\n\n";
        flush();
        usleep(20_000);
    }
}

/**
 * Holds a write transaction and an `flock` on the client's shard, a
 * persistent PDO transaction, a temp file and a socket, then ends the way
 * `end` names. The client's next request waits for both locks, so a lock
 * this request leaves held fails that request.
 */
function hold(string $dir, string $id, string $end, string $shard, string $port): void
{
    $persistent = pine($dir);
    $descriptors = count(scandir('/dev/fd')) - 2;
    header('X-Worker-Pid: ' . getmypid());
    header("X-Worker-Descriptors: {$descriptors}");

    $orders = new PDO("sqlite:{$dir}/orders-{$shard}.sqlite", options: [PDO::ATTR_TIMEOUT => 1]);
    // Waiting for a busy disk can take longer than the request timeout.
    $orders->exec('PRAGMA synchronous = OFF');
    $orders->exec('CREATE TABLE IF NOT EXISTS orders (vendor TEXT NOT NULL)');
    $orders->exec('BEGIN IMMEDIATE');
    $orders->exec("INSERT INTO orders VALUES ('Cedar Cable')");

    $persistent->beginTransaction();
    $persistent->query('SELECT count(*) FROM sqlite_master');

    $lock = fopen("{$dir}/orders-{$shard}.lock", 'c');
    flock($lock, LOCK_EX);
    $scratch = tmpfile();
    fwrite($scratch, 'Pine Pumps');
    $socket = stream_socket_client("tcp://127.0.0.1:{$port}");

    register_shutdown_function(static fn () => record($dir, "shutdown {$id}"));
    $receipt = new Receipt($dir, $id);

    match ($end) {
        'normal' => print 'held',
        'exit' => exit('held'),
        'exception' => throw new RuntimeException('Pine Pumps ledger is unavailable'),
        'redeclare' => redeclareBuiltin(),
        'memory' => exhaustMemory(),
        'disconnect' => stream(),
        'deadline' => sleep(2),
    };
}

function probe(string $dir, string $shard): void
{
    $orders = new PDO("sqlite:{$dir}/orders-{$shard}.sqlite", options: [PDO::ATTR_TIMEOUT => 0]);

    try {
        $orders->exec('BEGIN IMMEDIATE');
        $orders->exec('ROLLBACK');
        $writeLock = 'free';
    } catch (PDOException $error) {
        $writeLock = $error->getMessage();
    }
    $lock = fopen("{$dir}/orders-{$shard}.lock", 'c');

    header('Content-Type: application/json');
    echo json_encode([
        'pid' => getmypid(),
        'write_lock' => $writeLock,
        'flock' => flock($lock, LOCK_EX | LOCK_NB),
        'persistent_in_transaction' => pine($dir)->inTransaction(),
    ], JSON_THROW_ON_ERROR);
}

match (parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH)) {
    '/hold' => hold($_GET['dir'], $_GET['id'], $_GET['end'], $_GET['shard'], $_GET['port']),
    '/probe' => probe($_GET['dir'], $_GET['shard']),
};
