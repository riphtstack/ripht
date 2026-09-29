<?php

declare(strict_types=1);

/**
 * The fingerprint secret crosses out of band. The host keeps the secret in its own
 * memory and hands it to a fork child directly, so no process in the tree carries it in
 * its environment. The script cannot read the secret, so it asserts on the environment
 * keys instead, in the root and in a real `runProcess` child: `getenv('RIPHT_FP_SECRET')`
 * is false, no `getenv()` key and no `ReproducingFacts::$envVars` key names the secret,
 * and a wire minted in the root still verifies in the child.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/secret_out_of_band.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Fixtures\ConfigComproot;
use Ripht\Fixtures\ConfigEnv;
use Ripht\Fixtures\FingerprintWire;
use Ripht\Fixtures\ReportsSecretEnv;
use Ripht\Outcome\Completed;
use Ripht\Runtime\Runtime;
use Ripht\Wire;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * True when the keys cannot be read as a list, or any key names the fingerprint secret —
 * the exact name, or any other `RIPHT_FP_` key a host might carry it under.
 */
$namesSecret = static fn (mixed $keys): bool => !is_array($keys) || array_any(
    $keys,
    static fn (mixed $key): bool => is_string($key) && str_starts_with($key, 'RIPHT_FP_'),
);

$parentPid = getmypid() ?: 0;

/** A real-spawn runtime: not deterministic, so `runProcess` forks a sibling process. */
$runtime = new Runtime(
    registry: new ConfigComproot()->registry(),
    comprootClass: ConfigComproot::class,
    configSnapshot: ['label' => 'secret-out-of-band'],
    autoloadPath: __DIR__ . '/../vendor/autoload.php',
);

$out = $runtime->run(static function (Context $c): array {
    return [
        'rootFactsKeys' => array_map(strval(...), array_keys(ConfigEnv::of($c)->facts->envVars)),
        'child' => $c->runProcess(new ReportsSecretEnv(Wire::project(FingerprintWire::doc()))),
    ];
});

$rootFactsKeys = is_array($out) ? ($out['rootFactsKeys'] ?? null) : null;
$child = is_array($out) ? ($out['child'] ?? null) : null;

/** ROOT: the process env and the root-boot facts carry no secret key. */
$assert(getenv('RIPHT_FP_SECRET') === false, 'root: getenv(RIPHT_FP_SECRET) is false');
$assert(!$namesSecret(array_keys(getenv())), 'root: no getenv() key names the secret');
$assert(!$namesSecret($rootFactsKeys), 'root: no ReproducingFacts envVars key names the secret');

/** CHILD: a real sibling process, with the same absence, and the root-minted wire verifies. */
$report = $child instanceof Completed && is_array($child->value) ? $child->value : null;
$assert($report !== null, 'child: the reporting Runnable crossed and returned a Completed');
$assert(
    $report !== null && $report['pid'] !== $parentPid && $report['pid'] !== 0,
    'child: it ran in a different process',
);
$assert($report !== null && $report['secretEnv'] === false, 'child: getenv(RIPHT_FP_SECRET) is false');
$assert($report !== null && !$namesSecret($report['envKeys']), 'child: no getenv() key names the secret');
$assert($report !== null && !$namesSecret($report['factsKeys']), 'child: no ReproducingFacts envVars key names the secret');
$assert(
    $report !== null && $report['verified'] === true,
    'child: a wire minted in the root verifies in the child (the secret crossed out of band)',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
