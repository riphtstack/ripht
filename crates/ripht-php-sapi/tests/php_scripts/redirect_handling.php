<?php

declare(strict_types=1);

$type = $_GET['type'] ?? 'none';

if ($type === '301') {
    header('Location: /redirected.php', true, 301);
    echo 'Moved Permanently';
} elseif ($type === '302') {
    header('Location: /temporary.php');
    http_response_code(302);
    echo 'Found';
} elseif ($type === '303') {
    header('Location: /see-other.php', true, 303);
    echo 'See Other';
} elseif ($type === '307') {
    header('HTTP/1.1 307 Temporary Redirect');
    header('Location: /temp-redirect.php');
    echo 'Temporary Redirect';
} elseif ($type === '308') {
    header('HTTP/1.1 308 Permanent Redirect');
    header('Location: /perm-redirect.php');
    echo 'Permanent Redirect';
} elseif ($type === 'relative') {
    header('Location: ../other/path.php');
    echo 'Relative redirect';
} elseif ($type === 'external') {
    header('Location: https://example.com/external', true, 302);
    echo 'External redirect';
} else {
    header('Content-Type: application/json');
    echo json_encode(['status' => 'no redirect'], JSON_THROW_ON_ERROR);
}
