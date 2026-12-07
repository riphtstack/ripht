<?php

declare(strict_types=1);

header('Content-Type: application/json');

echo json_encode(
    ['hello' => $_GET['name'] ?? 'world', 'engine' => 'ripht'] + (getenv('APP_MODE') ? ['mode' => getenv('APP_MODE')] : []) + (isset($_GET['title']) ? ['slug' => greeter_slug($_GET['title'])] : []),
    JSON_THROW_ON_ERROR,
), "\n";
