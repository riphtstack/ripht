<?php

declare(strict_types=1);

/**
 * The classic shape, beside the router: one file, one endpoint, reached by its
 * own path. No controller class and no dispatch.
 *
 * In script-file mode the host resolves this file directly and hands anything
 * after it over as `PATH_INFO` -- try `/api/v1/ping.php/anything`. In
 * front-controller mode the file still matches the request path, but the host
 * leaves `PATH_INFO` empty, so a trailing segment falls through to the router
 * instead.
 */

header('Content-Type: application/json');

echo json_encode([
    'endpoint' => 'ping',
    'style' => 'one file, one endpoint -- no router involved',
    'SCRIPT_NAME' => $_SERVER['SCRIPT_NAME'] ?? '',
    'PATH_INFO' => $_SERVER['PATH_INFO'] ?? '(unset -- nothing followed the script name)',
], JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES | JSON_THROW_ON_ERROR), "\n";
