<?php

declare(strict_types=1);

function record(string $phase, array $fields = []): void
{
    $line = json_encode(['phase' => $phase, 'aborted' => connection_aborted()] + $fields, JSON_THROW_ON_ERROR);
    file_put_contents(getenv('RIPHT_DISCONNECT_RECORD'), $line . "\n", FILE_APPEND);
}

function tick(int $step): void
{
    echo "tick {$step}\n";
    flush();
    record('iteration', ['step' => $step]);
}

function finish(): void
{
    record('finish', ['finished' => fastcgi_finish_request()]);
}

register_shutdown_function(static fn () => record('shutdown'));
ignore_user_abort(($_GET['keep'] ?? '') === '1');

while (ob_get_level() > 0) {
    ob_end_flush();
}

switch ($_GET['mode'] ?? 'loop') {
    case 'loop':
        for ($step = 1; $step <= 5; $step++) {
            tick($step);
        }
        break;

    case 'drain':
        tick(1);
        ob_start();
        echo str_repeat('x', 128 * 1024);
        finish();
        break;

    case 'sent':
        tick(1);
        finish();
        break;

    case 'late':
        echo "body\n";
        finish();
        $closed = getenv('RIPHT_DISCONNECT_CLOSED');
        for ($wait = 0; $closed !== false && !file_exists($closed) && $wait < 10_000; $wait++) {
            usleep(1_000);
        }
        record('late', ['closed' => $closed !== false && file_exists($closed)]);
        echo "late\n";
        flush();
        break;

    case 'buffered':
        tick(1);
        ob_start();
        for ($step = 2; $step <= 5; $step++) {
            echo "tick {$step}\n";
            record('iteration', ['step' => $step]);
        }
        break;
}

record('end');
