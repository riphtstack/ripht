<?php

declare(strict_types=1);

$test = $_GET['test'] ?? 'basic';

if ($test === 'duplicate') {
    header('Set-Cookie: a=1; Path=/');
    header('Set-Cookie: b=2; Path=/; HttpOnly', false);
    header('Set-Cookie: c=3; Path=/; Secure', false);
} elseif ($test === 'multivalue') {
    header('X-Custom: value1');
    header('X-Custom: value2', false);
    header('X-Custom: value3', false);
} elseif ($test === 'cachecontrol') {
    header('Cache-Control: no-cache, no-store, must-revalidate');
    header('Pragma: no-cache');
    header('Expires: 0');
} elseif ($test === 'longvalue') {
    $long = str_repeat('x', 8000);
    header('X-Long-Header: ' . $long);
} elseif ($test === 'specialchars') {
    header("X-Tab-Header: before\tafter");
    header('X-Space-Header:  multiple   spaces  ');
} elseif ($test === 'remove') {
    header('X-To-Remove: value');
    header_remove('X-To-Remove');
    header('X-Kept: still here');
} elseif ($test === 'bytes') {
    header("X-Bytes: caf\xe9");
} elseif ($test === 'replace_status') {
    http_response_code(201);
    header('HTTP/1.1 204 No Content');
} elseif ($test === 'content_disposition') {
    header('Content-Type: application/octet-stream');
    header('Content-Disposition: attachment; filename="test file (1).txt"');
    echo 'file content';
    exit;
} else {
    header('Content-Type: application/json');
}

echo json_encode([
    'test' => $test,
    'headers_list' => headers_list(),
    'http_response_code' => http_response_code(),
], JSON_PRETTY_PRINT | JSON_THROW_ON_ERROR);
