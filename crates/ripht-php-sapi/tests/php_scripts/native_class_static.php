<?php

declare(strict_types=1);

use Host\Registry;

// The third slot is refused.
$slots = [Registry::slot('imports', 2), Registry::slot('imports', 2), Registry::slot('imports', 2)];
$held = Registry::release('imports');
$after = ['held' => $held, 'slot' => Registry::slot('imports', 2)];

$class = new ReflectionClass(Registry::class);

/** The message `$call` throws, or null. */
function thrown(callable $call): ?string
{
    try {
        $call();
    } catch (Throwable $error) {
        return $error::class . ': ' . $error->getMessage();
    }

    return null;
}

echo json_encode([
    'slots' => $slots,
    'after_release' => $after,
    'internal' => $class->isInternal(),
    'final' => $class->isFinal(),
    'abstract' => $class->isAbstract(),
    'instantiable' => $class->isInstantiable(),
    'static' => $class->getMethod('slot')->isStatic(),
    'new' => thrown(static fn () => new Registry()),
    'static_after_new' => Registry::release('imports'),
    'extension' => $class->getExtensionName(),
    'type_error' => thrown(static fn () => Registry::slot('imports', 'two')),
    'value_error' => thrown(static fn () => Registry::slot('imports', 0)),
], JSON_THROW_ON_ERROR), "\n";
