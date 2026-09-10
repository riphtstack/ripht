<?php

declare(strict_types=1);

if (($argv[1] ?? null) === '--fail') {
    exit(3);
}

echo json_encode(
    [
        'argv' => array_slice($argv, 1),
        'greeting' => getenv('GREETING'),
        'input' => file_get_contents('php://input'),
    ],
    JSON_THROW_ON_ERROR,
), "\n";
