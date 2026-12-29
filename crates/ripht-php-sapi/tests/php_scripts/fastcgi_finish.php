<?php

declare(strict_types=1);

header('X-Ripht-Finalized: yes');

echo json_encode([
    'available' => function_exists('fastcgi_finish_request'),
    'pre' => true,
], JSON_THROW_ON_ERROR);

$first = fastcgi_finish_request();
$second = fastcgi_finish_request();

file_put_contents(getenv('RIPHT_FASTCGI_FINISH_RESULT'), json_encode([
    'first' => $first,
    'second' => $second,
], JSON_THROW_ON_ERROR));

echo json_encode(['after' => true], JSON_THROW_ON_ERROR);
