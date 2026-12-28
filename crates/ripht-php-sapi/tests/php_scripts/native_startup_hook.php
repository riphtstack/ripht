<?php

declare(strict_types=1);

/**
 * Compiles twice: this file, then the one it includes. The host's startup hook
 * wrapped `zend_compile_file`, so Rust counts both.
 */

$included = require __DIR__ . '/native_startup_hook_included.php';

final class DeclaredByScript {}

echo json_encode([
    'included' => $included,
    'class' => class_exists('Ripht\Hooked', false),
    'declared' => Ripht\Hooked::noop(),
]), "\n";
