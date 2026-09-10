<?php

declare(strict_types=1);

header('Content-Type: application/json');

echo json_encode(
    [
        'hello' => $_GET['name'] ?? 'world',
        'engine' => 'ripht',
    ],
    JSON_THROW_ON_ERROR,
), "\n";
