<?php

declare(strict_types=1);

/**
 * Compiles twice: this file, then the one it includes. The host's startup hook
 * wrapped `zend_compile_file`, so Rust counts both.
 */

$included = require __DIR__ . '/native_startup_hook_included.php';

// Declared by this script, so only a lookup during the request finds it.
final class DeclaredByScript {}

echo json_encode([
    'included' => $included,
    'class' => class_exists('Ripht\Hooked', false),
    'declared' => Ripht\Hooked::noop(),
], JSON_THROW_ON_ERROR), "\n";
