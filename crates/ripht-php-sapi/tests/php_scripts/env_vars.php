<?php

declare(strict_types=1);

header('Content-Type: application/json');

$val = getenv('TEST_ENV_KEY');
$missing = getenv('MISSING_ENV_KEY');

echo json_encode([
    'TEST_ENV_KEY' => $val === false ? null : $val,
    'MISSING_ENV_KEY' => $missing === false ? null : $missing,
    'listed' => isset($_ENV['TEST_ENV_KEY']) || isset(getenv()['TEST_ENV_KEY']),
], JSON_PRETTY_PRINT | JSON_THROW_ON_ERROR);
