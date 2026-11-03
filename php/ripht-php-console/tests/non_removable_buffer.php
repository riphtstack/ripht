<?php

declare(strict_types=1);

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Exception\LogicFault;
use Ripht\Console\Session\DuplexConsole;

$flags = PHP_OUTPUT_HANDLER_CLEANABLE | PHP_OUTPUT_HANDLER_FLUSHABLE;
if (!ob_start(null, 0, $flags)) {
    throw new \RuntimeException('could not start the non-removable output buffer');
}

$fault = null;
try {
    new \ReflectionMethod(DuplexConsole::class, 'assertRemovableTopBuffer')->invoke(null);
} catch (LogicFault $caught) {
    $fault = $caught;
}

$ok = $fault instanceof LogicFault && str_contains($fault->getMessage(), 'not removable');
echo json_encode(['ok' => $ok, 'fault' => $fault?->getMessage()], JSON_PRETTY_PRINT), "\n";
exit($ok ? 0 : 1);
