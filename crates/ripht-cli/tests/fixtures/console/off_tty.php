<?php

declare(strict_types=1);

/**
 * Opens the console with the shared session config while stdin and stdout are not a terminal, and
 * prints what the handler answered as one JSON document.
 */
require __DIR__ . '/duplex.php';

$config = file_get_contents(__DIR__ . '/session-config.json');

echo json_encode(console_exchange($config === false ? '' : $config), JSON_THROW_ON_ERROR);
