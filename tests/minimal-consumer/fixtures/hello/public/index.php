<?php

declare(strict_types=1);

header('Content-Type: application/json');

$environment = getenv('APP_ENV');
if ($environment !== false) {
    header("X-App-Env: {$environment}");
}

function greet(string $name): string
{
    return json_encode(['hello' => $name], flags: JSON_THROW_ON_ERROR);
}

$name = $_GET['name'] ?? 'world';
if (isset($_GET['title']) && function_exists('slugify')) {
    $name = slugify($_GET['title']);
}

echo greet($name), "\n";
