<?php

declare(strict_types=1);

/**
 * Large input test script.
 * 
 * Tests handling of large request bodies.
 */

header('Content-Type: application/json');

$input = file_get_contents('php://input');
$inputLength = strlen($input);

$response = [
    'method' => $_SERVER['REQUEST_METHOD'] ?? 'UNKNOWN',
    'content_length' => $_SERVER['CONTENT_LENGTH'] ?? null,
    'input_length' => $inputLength,
    'input_received' => $inputLength > 0,
];

echo json_encode($response, JSON_PRETTY_PRINT | JSON_THROW_ON_ERROR);

