<?php

declare(strict_types=1);

/**
 * A deterministic crossing returns the reply a real child would. Each unit runs once
 * in-process under the deterministic runtime and once in a spawned sibling, and the two
 * outcomes must be identical: the same `Completion` class, `===` on a `Completed` value,
 * the class and message of a `Threw`, the reason of a `HostFault`. The samples are the
 * value shapes a live reply and a coded one would disagree on: a float with a zero
 * fraction, negative zero, a backed enum case, a nested array holding a
 * `JsonSerializable`, a value JSON cannot carry at all (`INF` inside an array), and a throw.
 *
 * A reply carries data only. A result that is not wire-safe settles as
 * `HostFault(return_not_wire_safe)` on both paths, never as an empty or partial value: a
 * closure bare or inside an array, a generator, a `WeakMap`, a plain object with or without
 * public properties, a `\stdClass` holding a closure, and a `JsonSerializable` whose
 * serialized form is a closure or which throws. A backed enum, a `JsonSerializable` nested
 * inside another, a `\stdClass` of scalars, and nested arrays still complete.
 *
 * The init side refuses the same way before anything crosses: projecting a unit or a
 * crossed override whose constructor argument is an object throws
 * `InvalidArgumentException` from `Wire::project`, on both paths.
 *
 * Floats keep their type across both crossings: `2.0` returns as float `2.0` and `-0.0` as
 * float `-0.0`, and a float field of the work (`2.0`, `-0.0`) reaches the far unit intact.
 *
 * The deterministic refusals stay as they were: a unit the app does not declare is
 * `Refused(undeclared)`, and an app the Runtime does not declare is `Refused(unknown_app)`.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/crossing_fidelity.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\Boom;
use Ripht\Fixtures\CarriesObject;
use Ripht\Fixtures\EchoesFloat;
use Ripht\Fixtures\ReturnsSample;
use Ripht\Outcome\Completed;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Refused;
use Ripht\Outcome\Threw;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$apps = Apps::single(new AppEntry(__DIR__ . '/fixtures/boot/fidelity.php'));

/** @var array<string, Runnable> $units */
$units = [
    'float' => new ReturnsSample('float'),
    'negative_zero' => new ReturnsSample('negative_zero'),
    'enum' => new ReturnsSample('enum'),
    'nested' => new ReturnsSample('nested'),
    'closure' => new ReturnsSample('closure'),
    'infinite' => new ReturnsSample('infinite'),
    'bare_closure' => new ReturnsSample('bare_closure'),
    'generator' => new ReturnsSample('generator'),
    'weak_map' => new ReturnsSample('weak_map'),
    'empty_object' => new ReturnsSample('empty_object'),
    'public_object' => new ReturnsSample('public_object'),
    'stdclass_closure' => new ReturnsSample('stdclass_closure'),
    'serializes_closure' => new ReturnsSample('serializes_closure'),
    'serialize_fails' => new ReturnsSample('serialize_fails'),
    'nested_serializable' => new ReturnsSample('nested_serializable'),
    'stdclass_scalars' => new ReturnsSample('stdclass_scalars'),
    'nested_arrays' => new ReturnsSample('nested_arrays'),
    'bad_utf8' => new ReturnsSample('bad_utf8'),
    'bad_utf8_key' => new ReturnsSample('bad_utf8_key'),
    'multibyte' => new ReturnsSample('multibyte'),
    'threw' => new Boom('fidelity-boom'),
    'float_field' => new EchoesFloat(2.0),
    'negative_zero_field' => new EchoesFloat(-0.0),
];

/**
 * Run every unit through one Runtime.
 *
 * @param array<string, Runnable> $units
 * @return array<string, Completion|Refused>
 */
$cross = static fn (Runtime $runtime, array $units): array => $runtime->run(
    static fn (Context $c): array => array_map(
        static fn (Runnable $unit): Completion|Refused => $c->runProcess($unit),
        $units,
    ),
);

$outcomes = [
    'deterministic' => $cross(new Runtime(deterministic: true, apps: $apps), $units),
    'real' => $cross(new Runtime(apps: $apps), $units),
];

/** What two crossings must agree on for one outcome. */
$shape = static fn (Completion|Refused $outcome): array => match (true) {
    $outcome instanceof Completed => [Completed::class, $outcome->value],
    $outcome instanceof Threw => [Threw::class, $outcome->class, $outcome->message],
    $outcome instanceof HostFault => [HostFault::class, $outcome->reason],
    $outcome instanceof Refused => [Refused::class, $outcome->class, $outcome->reason],
    default => [$outcome::class],
};

/** A readable form of a shape for a failure label; `-0.0` and `2.0` keep their fraction. */
$show = static fn (array $shape): string => json_encode(
    array_map(static fn (mixed $part): mixed => is_object($part) ? get_debug_type($part) : $part, $shape),
    JSON_PRESERVE_ZERO_FRACTION | JSON_PARTIAL_OUTPUT_ON_ERROR,
) ?: '?';

/** 1) Every unit replies identically across the two crossings. */
foreach (array_keys($units) as $name) {
    $deterministic = $shape($outcomes['deterministic'][$name]);
    $real = $shape($outcomes['real'][$name]);
    $assert(
        $deterministic === $real,
        sprintf('%s: deterministic %s === real %s', $name, $show($deterministic), $show($real)),
    );
}

/** 2) The outcome class each sample settles as, on both paths. */
$notWireSafe = [
    'closure',
    'bare_closure',
    'generator',
    'weak_map',
    'empty_object',
    'public_object',
    'stdclass_closure',
    'serializes_closure',
    'serialize_fails',
    'bad_utf8',
    'bad_utf8_key',
];
$expected = [
    'float' => Completed::class,
    'negative_zero' => Completed::class,
    'enum' => Completed::class,
    'nested' => Completed::class,
    'infinite' => HostFault::class,
    'threw' => Threw::class,
    'float_field' => Completed::class,
    'negative_zero_field' => Completed::class,
    'nested_serializable' => Completed::class,
    'multibyte' => Completed::class,
    'stdclass_scalars' => Completed::class,
    'nested_arrays' => Completed::class,
    ...array_fill_keys($notWireSafe, HostFault::class),
];
foreach ($outcomes as $mode => $byUnit) {
    foreach ($expected as $name => $class) {
        $got = $byUnit[$name]::class;
        $assert($byUnit[$name] instanceof $class, "{$mode} {$name}: settles as {$class} (got {$got})");
    }
    $infinite = $byUnit['infinite'];
    $assert(
        $infinite instanceof HostFault && $infinite->reason === 'return_not_wire_safe',
        "{$mode}: INF inside the returned array is HostFault(return_not_wire_safe)",
    );
    foreach ($notWireSafe as $name) {
        $outcome = $byUnit[$name];
        $assert(
            $outcome instanceof HostFault && $outcome->reason === 'return_not_wire_safe',
            "{$mode} {$name}: settles as HostFault(return_not_wire_safe)",
        );
    }
    $data = [
        'nested_serializable' => ['from' => ['x' => 1, 'y' => 2], 'to' => ['x' => 3, 'y' => 4]],
        'stdclass_scalars' => ['id' => 1, 'name' => 'one', 'ratio' => 0.5, 'on' => true, 'none' => null],
        'nested_arrays' => ['a' => [1, [2, [3, ['deep' => true]]]], 'b' => []],
    ];
    foreach ($data as $name => $value) {
        $outcome = $byUnit[$name];
        $assert(
            $outcome instanceof Completed && $outcome->value === $value,
            "{$mode} {$name}: completes with its data",
        );
    }
    $enum = $byUnit['enum'];
    $assert($enum instanceof Completed && $enum->value === 'h', "{$mode}: a backed enum case crosses back as its value 'h'");
    $nested = $byUnit['nested'];
    $assert(
        $nested instanceof Completed
            && $nested->value === ['outer' => ['point' => ['x' => 1, 'y' => 2], 'list' => [1, 2.5, 'three']]],
        "{$mode}: a nested JsonSerializable crosses back as its serialized array",
    );
    foreach (['float', 'float_field'] as $name) {
        $float = $byUnit[$name];
        $assert($float instanceof Completed && $float->value === 2.0, "{$mode} {$name}: 2.0 crosses as float 2.0");
    }
    foreach (['negative_zero', 'negative_zero_field'] as $name) {
        $zero = $byUnit[$name];
        $assert(
            $zero instanceof Completed && $zero->value === -0.0 && fdiv(1, $zero->value) === -INF,
            "{$mode} {$name}: -0.0 crosses as float -0.0, sign kept",
        );
    }
    $threw = $byUnit['threw'];
    $assert(
        $threw instanceof Threw && $threw->class === 'RuntimeException' && $threw->message === 'fidelity-boom',
        "{$mode}: a throw crosses back as Threw(RuntimeException, fidelity-boom)",
    );
}

/** 3) The deterministic refusals are unchanged. */
$refusals = new Runtime(deterministic: true, apps: $apps)->run(static fn (Context $c): array => [
    'undeclared' => $c->runProcess(new Adder(1, 2)),
    'unknown_app' => $c->runProcess(new ReturnsSample('float'), app: 'absent'),
]);
$assert(
    $refusals['undeclared'] instanceof Refused
        && $refusals['undeclared']->class === Adder::class
        && $refusals['undeclared']->reason === 'undeclared',
    'deterministic: a unit the app does not declare is Refused(undeclared)',
);
$assert(
    $refusals['unknown_app'] instanceof Refused
        && $refusals['unknown_app']->class === ''
        && $refusals['unknown_app']->reason === 'unknown_app',
    'deterministic: an app the Runtime does not declare is Refused(unknown_app)',
);

/**
 * 4) A work or a crossed override whose constructor argument is not data throws from its
 *    projection, on both paths, before any crossing starts.
 */
$projection = static fn (Runtime $runtime): array => $runtime->run(static fn (Context $c): array => array_map(
    static function (callable $call): string {
        try {
            $call();
        } catch (\InvalidArgumentException) {
            return 'refused';
        }

        return 'crossed';
    },
    [
        'work' => static fn (): mixed => $c->runProcess(new CarriesObject(static fn (): int => 1)),
        'override' => static fn (): mixed => $c->runProcess(
            new ReturnsSample('float'),
            [new CarriesObject(new \stdClass())],
        ),
    ],
));
foreach (['deterministic' => true, 'real' => false] as $mode => $deterministic) {
    foreach ($projection(new Runtime(deterministic: $deterministic, apps: $apps)) as $name => $result) {
        $assert($result === 'refused', "{$mode} {$name}: an object constructor argument throws from its projection");
    }
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
