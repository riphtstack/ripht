<?php

declare(strict_types=1);

header('Content-Type: application/json');

$action = $_GET['action'] ?? 'normal';

$record = static function (string $step): void {
    $marker = getenv('RIPHT_SHUTDOWN_MARKER_PATH');

    if ($marker !== false) {
        file_put_contents($marker, "{$step} ", FILE_APPEND);
    }
};

register_shutdown_function($record, 'shutdown');

final class TestObject
{
    public function __construct(private readonly Closure $record)
    {
    }

    public function __destruct()
    {
        ($this->record)('destructor');
    }
}

$obj = new TestObject($record);

if ($action === 'exit_code') {
    echo json_encode(['will_exit' => true, 'code' => 42], JSON_THROW_ON_ERROR);
    exit(42);
} elseif ($action === 'exit_zero') {
    echo json_encode(['will_exit' => true, 'code' => 0], JSON_THROW_ON_ERROR);
    exit(0);
} elseif ($action === 'die_message') {
    echo json_encode(['will_die' => true], JSON_THROW_ON_ERROR);
    die('Dying with message');
} elseif ($action === 'return') {
    echo json_encode(['will_return' => true], JSON_THROW_ON_ERROR);
    return;
} elseif ($action === 'fatal') {
    echo json_encode(['will_fatal' => true], JSON_THROW_ON_ERROR);
    nonexistent_function();
} else {
    echo json_encode([
        'action' => $action,
        'status' => 'completed normally',
        'shutdown_registered' => true,
        'object_created' => true,
    ], JSON_PRETTY_PRINT | JSON_THROW_ON_ERROR);
}
