<?php

declare(strict_types=1);

/**
 * Debug dumps never print an app's resolved config values. `var_dump` and `print_r` reach
 * the config through `AppEntry` (directly, or from a live `Context` holding `Apps`) and
 * through `Boot`; both mask every config value as `[redacted]` and keep the keys, so a dump
 * still shows the shape. A stack trace through either constructor carries the config as a
 * `SensitiveParameterValue`, never the array. Code that reads the property directly still
 * gets the real value.
 *
 * The secret `tok-9f3c` sits both in a key the app lists as secret (`token`) and in one it
 * does not (`db.url`), since masking covers every value.
 *
 * A `Context` dump never prints a closure either. A teardown hook, the derivation hook, and the
 * teardown-fault sink are often closures bound to a module object, and a closure dump prints
 * its bound `$this` with every property. The dump shows the hook count and whether each sink
 * is installed instead; the carried value is shown through its own `__debugInfo`.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/debug_redaction.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Boot;
use Ripht\BootRefused;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Runtime\FactsBuilder;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$secret = 'tok-9f3c';
$config = ['db' => ['url' => "postgres://u:{$secret}@h/db"], 'token' => $secret];
$app = __DIR__ . '/fixtures/boot/app.php';

/** @return array{var_dump: string, print_r: string} */
$dumps = static function (mixed $value): array {
    ob_start();
    var_dump($value);
    $varDump = (string) ob_get_clean();

    return ['var_dump' => $varDump, 'print_r' => print_r($value, true)];
};

$assertMasked = static function (string $subject, string $output) use ($assert, $secret): void {
    $assert(!str_contains($output, $secret), "{$subject} never prints the secret");
    $assert(str_contains($output, '[redacted]'), "{$subject} prints the mask");
    foreach (['db', 'url', 'token'] as $key) {
        $assert(str_contains($output, $key), "{$subject} keeps the key `{$key}`");
    }
};

/** 1) A live `Context`, dumped from inside `Runtime::run`, reaches the config through `Apps`. */
$contextDumps = new Runtime(
    deterministic: true,
    apps: Apps::single(new AppEntry($app, config: $config, secretKeys: ['token'])),
)->run(static fn (Context $context): array => $dumps($context));
$assert(is_array($contextDumps), 'Runtime::run returned the Context dumps');
foreach (is_array($contextDumps) ? $contextDumps : [] as $kind => $output) {
    $assertMasked("{$kind} of a live Context", $output);
}

/** 2) A bare `AppEntry`. */
$entry = new AppEntry($app, config: $config, secretKeys: ['token']);
foreach ($dumps($entry) as $kind => $output) {
    $assertMasked("{$kind} of an AppEntry", $output);
    $assert(str_contains($output, $entry->path), "{$kind} of an AppEntry keeps the path");
}

/** 3) A `Boot` built the way root boot and every crossing build it. */
$boot = FactsBuilder::build($config);
foreach ($dumps($boot) as $kind => $output) {
    $assertMasked("{$kind} of a Boot", $output);
    $assert(str_contains($output, $boot->buildFingerprint), "{$kind} of a Boot keeps the other fields as-is");
}

/** 4) Reads are unaffected. */
$assert($entry->config['token'] === $secret, 'AppEntry::$config still reads the real value');
$assert($boot->config === $config, 'Boot::$config still reads the real value');

/**
 * 5) A throw from inside `new AppEntry` with a bad boot path. With argument capture on, the
 *    constructor's frame carries `$config` and `$secretKeys` as `SensitiveParameterValue`.
 */
ini_set('zend.exception_ignore_args', '0');
$thrown = null;
try {
    new AppEntry(__DIR__ . '/fixtures/boot/absent.php', config: $config, secretKeys: ['token']);
} catch (BootRefused $e) {
    $thrown = $e;
}
$assert($thrown instanceof BootRefused, 'a bad boot path throws BootRefused');
if ($thrown instanceof BootRefused) {
    $assert(!str_contains($thrown->getTraceAsString(), $secret), 'the trace string never contains the secret');
    $frame = array_find(
        $thrown->getTrace(),
        static fn (array $f): bool => ($f['class'] ?? null) === AppEntry::class && $f['function'] === '__construct',
    );
    $args = is_array($frame) ? $frame['args'] ?? [] : [];
    $assert(count($args) === 3, 'the constructor frame captured its arguments');
    $assert(
        ($args[1] ?? null) instanceof SensitiveParameterValue && ($args[2] ?? null) instanceof SensitiveParameterValue,
        'the constructor frame carries config and secretKeys as SensitiveParameterValue',
    );
    $assert(!str_contains(print_r($thrown->getTrace(), true), $secret), 'a dump of the trace never contains the secret');
}

/**
 * 6) Closures bound to an object holding a secret: a teardown hook, the derivation hook, and
 *    the teardown-fault sink. The root dump and a derived child's dump (whose parent holds the
 *    hook) both leave the secret out and show the hook count.
 */
$module = new class ('tok-SECRET') {
    public function __construct(private readonly string $token) {}

    public function reapHook(): Closure
    {
        return fn (Completion $completion): int => strlen($this->token);
    }

    public function sink(): Closure
    {
        return fn (mixed ...$args): int => strlen($this->token);
    }
};
$carriedValue = new class ('tok-CARRIED') {
    public function __construct(private readonly string $token) {}

    /** @return array{shown: string} */
    public function __debugInfo(): array
    {
        return ['shown' => 'carried-debug-view'];
    }

    public function token(): string
    {
        return $this->token;
    }
};
$closureDumps = new Runtime(
    deterministic: true,
    onScopeDerived: $module->sink(),
    onTeardownFault: $module->sink(),
)->run(static function (Context $context) use ($dumps, $module, $carriedValue): array {
    $context->onReap($module->reapHook());
    $context->onReap(Closure::bind(static fn (Completion $completion): null => null, null, null));
    $carrying = $context->withCarried($carriedValue);

    return [
        'root' => $dumps($context),
        'derived' => $dumps($context->withDeadline(5.0)),
        'carrying' => $dumps($carrying),
    ];
});
$assert(is_array($closureDumps), 'Runtime::run returned the closure dumps');
foreach (is_array($closureDumps) ? $closureDumps : [] as $scope => $pair) {
    foreach ($pair as $kind => $output) {
        $assert(!str_contains($output, 'tok-SECRET'), "{$kind} of the {$scope} Context never prints a bound secret");
        $assert(!str_contains($output, 'Closure'), "{$kind} of the {$scope} Context never prints a closure");
        $assert(
            !str_contains($output, 'Scheduler Object') && !str_contains($output, 'object(Ripht\\Runtime\\Scheduler)'),
            "{$kind} of the {$scope} Context never walks the scheduler",
        );
    }
}
foreach (is_array($closureDumps) ? $closureDumps['root'] : [] as $kind => $output) {
    $assert(preg_match('/\[?"?reapHooks"?\]?\W+(int\()?2\b/', $output) === 1, "{$kind} of the root Context shows the hook count");
    $assert(str_contains($output, 'onScopeDerived'), "{$kind} of the root Context names the derivation hook");
}

/** 7) A carried object with its own `__debugInfo` is shown through it. */
foreach (is_array($closureDumps) ? $closureDumps['carrying'] : [] as $kind => $output) {
    $assert(str_contains($output, 'carried-debug-view'), "{$kind} of a carrying Context shows the carried value's debug view");
    $assert(!str_contains($output, $carriedValue->token()), "{$kind} of a carrying Context keeps the carried value's hidden field out");
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
