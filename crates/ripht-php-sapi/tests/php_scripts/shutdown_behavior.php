<?php

header('Content-Type: application/json');

$action = $_GET['action'] ?? 'normal';

$record = static function (string $step): void {
    $marker = getenv('RIPHT_SHUTDOWN_MARKER_PATH');

    if ($marker !== false) {
        file_put_contents($marker, "{$step} ", FILE_APPEND);
    }
};

register_shutdown_function($record, 'shutdown');

class TestObject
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

switch ($action) {
    case 'exit_code':
        echo json_encode(['will_exit' => true, 'code' => 42]);
        exit(42);

    case 'exit_zero':
        echo json_encode(['will_exit' => true, 'code' => 0]);
        exit(0);

    case 'die_message':
        echo json_encode(['will_die' => true]);
        die('Dying with message');

    case 'return':
        echo json_encode(['will_return' => true]);
        return;

    case 'fatal':
        echo json_encode(['will_fatal' => true]);
        nonexistent_function();
        break;

    default:
        echo json_encode([
            'action' => $action,
            'status' => 'completed normally',
            'shutdown_registered' => true,
            'object_created' => true,
        ], JSON_PRETTY_PRINT);
}
