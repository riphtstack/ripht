<?php

declare(strict_types=1);

function exhaustMemory(): never
{
    ini_set('memory_limit', '32M');
    $hoard = [];

    while (true) {
        $hoard[] = str_repeat('x', 1 << 20);
    }
}

function waitFor(string $path): void
{
    $until = microtime(true) + 10;

    while (!file_exists($path) && microtime(true) < $until) {
        usleep(1_000);
        clearstatcache();
        // A cancel stops the response at the next flush.
        flush();
    }
}

function redeclareBuiltin(): void
{
    function strlen(): int
    {
        return 0;
    }
}

function finishThenWork(): void
{
    fastcgi_finish_request();
    usleep(20_000);
}

function finishAndWait(string $path): void
{
    fastcgi_finish_request();
    waitFor($path);
}

$dir = $_GET['dir'];
$end = $_GET['end'];

$ledger = new PDO("sqlite:{$dir}/cedar.sqlite", options: [PDO::ATTR_TIMEOUT => 0]);
$ledger->exec('CREATE TABLE IF NOT EXISTS ledger (vendor TEXT)');
$ledger->exec('BEGIN IMMEDIATE');
$ledger->exec("INSERT INTO ledger VALUES ('Vendor A')");

$persistent = new PDO("sqlite:{$dir}/pine.sqlite", options: [PDO::ATTR_PERSISTENT => true]);
$persistent->exec('CREATE TABLE IF NOT EXISTS ledger (vendor TEXT)');
$persistent->exec('CREATE TEMP TABLE IF NOT EXISTS connection_marker (id INTEGER)');
$persistent->beginTransaction();
$persistent->exec("INSERT INTO ledger VALUES ('Vendor B')");

$lock = fopen("{$dir}/lock", 'c');
if (!flock($lock, LOCK_EX | LOCK_NB)) {
    throw new RuntimeException('Another request holds the lock');
}
$temp = tmpfile();
fwrite($temp, 'Vendor C');
$socket = stream_socket_client("tcp://127.0.0.1:{$_GET['port']}");

register_shutdown_function(static fn () => file_put_contents("{$dir}/shutdown", $end));
$guard = new class ("{$dir}/destructor", $end) {
    public function __construct(private string $marker, private string $end) {}

    public function __destruct()
    {
        file_put_contents($this->marker, $this->end);
    }
};

ob_start();
ob_start();
echo 'held';
file_put_contents("{$dir}/ready", (string) getmypid());

match ($end) {
    'normal' => null,
    'exit' => exit(),
    'exception' => throw new RuntimeException('Vendor B ledger is unavailable'),
    'fatal' => undefined_vendor_lookup(),
    'redeclare' => redeclareBuiltin(),
    'memory' => exhaustMemory(),
    'deadline', 'cancel' => waitFor("{$dir}/release"),
    'finish' => finishThenWork(),
    'finish_and_wait' => finishAndWait("{$dir}/release"),
};
