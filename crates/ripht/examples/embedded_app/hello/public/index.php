<?php

declare(strict_types=1);

header('Content-Type: application/json');

echo json_encode([
    'hello' => $_GET['name'] ?? 'world',
    'root' => dirname(__DIR__),
    'worker' => getmypid(),
], JSON_THROW_ON_ERROR | JSON_UNESCAPED_SLASHES), "\n";
