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
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/debug_redaction.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Boot;
use Ripht\BootRefused;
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

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
