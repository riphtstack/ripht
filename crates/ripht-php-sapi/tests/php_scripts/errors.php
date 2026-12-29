<?php

declare(strict_types=1);

/**
 * Tests PHP logging and error generation.
 *
 * Note: error_log() is confusingly named - it logs TO the error log,
 * but at LOG_NOTICE level (5), not LOG_ERR. This is just how PHP works.
 *
 * trigger_error() with display_errors=On goes straight to output (HTML),
 * not through log_message callback. You will see these in the response body.
 */

header('Content-Type: application/json');
// Routed through SAPI log_message at LOG_NOTICE (5), not LOG_ERR.
error_log('Sending an error log...');
// With display_errors on, trigger_error writes straight to response output.
trigger_error('Sending a warning...', E_USER_WARNING);
trigger_error('Sending a notice...', E_USER_NOTICE);

echo json_encode([
    'status' => 'ok',
    'note' => 'check the output above for trigger_error messages',
], JSON_PRETTY_PRINT | JSON_THROW_ON_ERROR);

