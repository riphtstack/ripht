<?php

declare(strict_types=1);

echo json_encode([
    'first' => getenv('RIPHT_TEST_FIRST'),
    'second' => getenv('RIPHT_TEST_SECOND'),
]);
