<?php

declare(strict_types=1);

header('Content-Type: application/json');

$action = $_GET['action'] ?? 'normal';

$shutdown_ran = false;
$destructor_ran = false;

register_shutdown_function(function () use (&$shutdown_ran) {
    $shutdown_ran = true;
    file_put_contents('/tmp/php_shutdown_test.txt', 'shutdown');
});

final class TestObject
{
    public function __destruct()
    {
        file_put_contents('/tmp/php_destructor_test.txt', 'destructor');
    }
}

$obj = new TestObject();

if ($action === 'exit_code') {
    echo json_encode(['will_exit' => true, 'code' => 42]);
    exit(42);
} elseif ($action === 'exit_zero') {
    echo json_encode(['will_exit' => true, 'code' => 0]);
    exit(0);
} elseif ($action === 'die_message') {
    echo json_encode(['will_die' => true]);
    die('Dying with message');
} elseif ($action === 'return') {
    echo json_encode(['will_return' => true]);
    return;
} elseif ($action === 'fatal') {
    echo json_encode(['will_fatal' => true]);
    nonexistent_function();
} else {
    echo json_encode([
        'action' => $action,
        'status' => 'completed normally',
        'shutdown_registered' => true,
        'object_created' => true,
    ], JSON_PRETTY_PRINT);
}
