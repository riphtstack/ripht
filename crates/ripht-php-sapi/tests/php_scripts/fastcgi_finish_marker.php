<?php

declare(strict_types=1);

echo json_encode([
    'pre' => true,
], JSON_THROW_ON_ERROR);

$finished = fastcgi_finish_request();

file_put_contents(getenv('RIPHT_FASTCGI_MARKER_PATH'), json_encode([
    'finished' => $finished,
    'marker' => 'after-finish',
], JSON_THROW_ON_ERROR));
