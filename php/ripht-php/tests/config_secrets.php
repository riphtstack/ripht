<?php

declare(strict_types=1);

/**
 * Config secrets: the `secretKeys` carry + the `Redact` egress utility + the runnable
 * resolver example. An app's `secretKeys` is a SEPARATE manifest (egress/redaction
 * metadata) on its `AppEntry`, NOT a `Boot` field: the app's env never reads it. It is
 * threaded Runtime → Context with the declared apps, and crosses BESIDE that app's
 * `config_snapshot` in the fork init frame so a fork child's traces can redact too. The
 * resolver itself is consumer code (the example).
 *
 *  - REDACT: `Redact::apply` masks each listed key, leaves the rest, preserves key order,
 *    and never masks a non-listed key.
 *  - CARRY: `ProcessCodec::encodeInit` carries `secret_keys` immediately beside
 *    `config_snapshot`; a Context threads its apps (and their `secretKeys`) immutably to
 *    derived scopes; a deterministic `runProcess` with `secretKeys` set still Completes.
 *  - NOT A FACT: `Boot` has NO `secretKeys` field — config crosses as a fact, the secret
 *    manifest does not.
 *  - EXAMPLE: the runnable resolver example layers/interpolates a snapshot, the app's env
 *    types it into an Env, a config-derived value surfaces, and `Redact` masks the secret.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/config_secrets.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Boot;
use Ripht\Config\Redact;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\ReportsFacts;
use Ripht\Outcome\Completed;
use Ripht\Outcome\Refused;
use Ripht\Runtime\Context as ConcreteContext;
use Ripht\Runtime\ProcessCodec;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$boot = __DIR__ . '/fixtures/boot';

/**
 * 1) REDACT: a listed key is masked, the rest are untouched, and the key order is preserved.
 */
$redacted = Redact::apply(['db' => 'x', 'pw' => 's3cret'], ['pw']);
$assert($redacted['pw'] === Redact::MASK, 'Redact masks the value of a listed secret key');
$assert($redacted['db'] === 'x', 'Redact leaves a non-secret value untouched');
$assert(array_keys($redacted) === ['db', 'pw'], 'Redact preserves the original key order');

/** 1b) A key that is NOT in the manifest is never masked. */
$untouched = Redact::apply(['a' => 1, 'b' => 2], ['missing']);
$assert($untouched === ['a' => 1, 'b' => 2], 'Redact never masks a key absent from the manifest');

/**
 * 2) CARRY — init frame: `ProcessCodec::encodeInit` places `secret_keys` in the init body
 *    immediately BESIDE `config_snapshot`, carrying the given manifest verbatim.
 */
$wire = ['v' => 1, 'class' => 'X', 'args' => [], 'id' => 'id-1', 'caps' => [], 'fp' => 'fp-1'];
$entry = new AppEntry("{$boot}/app.php", config: ['db' => 'x', 'factor' => 10], secretKeys: ['db', 'token']);
$initJson = ProcessCodec::encodeInit('main', $entry, $wire, []);
$init = json_decode($initJson, true, 512, JSON_THROW_ON_ERROR);
$assert(is_array($init) && ($init['secret_keys'] ?? null) === ['db', 'token'], 'the init frame carries secret_keys with the given manifest');
$initKeys = is_array($init) ? array_keys($init) : [];
$configPos = array_search('config_snapshot', $initKeys, true);
$secretPos = array_search('secret_keys', $initKeys, true);
$assert(
    is_int($configPos) && is_int($secretPos) && $secretPos === $configPos + 1,
    'secret_keys sits immediately BESIDE config_snapshot in the init frame',
);

/**
 * 3) CARRY — threading: a Context stores the apps it was built with, each app's secret
 *    keys included, and copies them immutably onto every derived scope. This is the only
 *    observable point of the carry, since no far-side code reads it.
 */
$threaded = Apps::single(new AppEntry("{$boot}/app.php", secretKeys: ['alpha', 'beta']));
$root = new ConcreteContext(new Scheduler(true), apps: $threaded);
$child = $root->child();
$appsProp = new ReflectionProperty(ConcreteContext::class, 'apps');
$rootApps = $appsProp->getValue($root);
$childApps = $appsProp->getValue($child);
$assert($rootApps instanceof Apps && $rootApps->get('main')?->secretKeys === ['alpha', 'beta'], "a Context stores its apps with each app's secretKeys");
$assert($childApps === $rootApps, 'a derived scope inherits the apps immutably (copied down)');

/**
 * 4) CARRY — end to end: a deterministic runProcess with secretKeys set on the Runtime still
 *    Completes; the manifest rides the real init frame without disturbing the crossing.
 */
$crossing = new Runtime(
    deterministic: true,
    apps: Apps::single(new AppEntry("{$boot}/app.php", config: ['factor' => 10], secretKeys: ['factor'])),
)->run(static fn (Context $c): Completion|Refused => $c->runProcess(new Adder(20, 22)));
$assert(
    $crossing instanceof Completed && is_array($crossing->value) && ($crossing->value['sum'] ?? null) === 42,
    'a deterministic runProcess with secretKeys set still Completes (the carry rides the real init unharmed)',
);

/**
 * 5) NOT A FACT: the config crosses as data (facts.config), but `Boot` has NO secretKeys
 *    field — the manifest is egress metadata, never a fact the app's env reads.
 */
$factsOut = new Runtime(
    deterministic: true,
    apps: Apps::single(new AppEntry("{$boot}/config.php", config: ['label' => 'secret-demo'], secretKeys: ['label'])),
)->run(static fn (Context $c): Completion|Refused => $c->runProcess(new ReportsFacts()));
/** The far `Boot` crosses back as its public fields, as from a real child; rebuild it here. */
$factsFields = $factsOut instanceof Completed ? $factsOut->value : null;
$facts = is_array($factsFields) ? new Boot(...$factsFields) : null;
$assert($facts instanceof Boot, 'the crossing returned the far Boot');
$assert($facts instanceof Boot && $facts->config === ['label' => 'secret-demo'], 'the config slice crossed as a fact (facts.config)');
$assert(
    property_exists(Boot::class, 'secretKeys') === false,
    'Boot has NO secretKeys field — the manifest is NOT a fact the env can read',
);

/**
 * 6) EXAMPLE: the runnable resolver example produces a snapshot the app's env types into an
 *    Env, a config-derived value surfaces, and Redact masks the secret before the log line.
 *    Reusing the example proves it end-to-end without duplicating the resolver here.
 */
require_once __DIR__ . '/../examples/config_resolution.php';
$demo = \Ripht\Examples\config_resolution_demo();
$assert(($demo['app_name'] ?? null) === 'ripht-config-demo', 'the resolver layered files over defaults (app_name typed into the Env)');
$assert(($demo['db_dsn'] ?? null) === 'pgsql://db.internal:5432/app', 'the resolver interpolated ${VAR} from the env map (db_dsn)');
$assert(($demo['log_level'] ?? null) === 'notice', 'the envVars layer beat the per-env overlay (log_level)');
$assert(($demo['cache_ttl'] ?? null) === 120, 'a config-derived non-string value surfaced typed in the Env (cache_ttl)');
$assert(($demo['secret_masked'] ?? false) === true, 'Redact masked the secret before the log line');
$assert(($demo['secret_absent_from_log'] ?? false) === true, 'the raw secret never reached the log line');
$demoRedacted = $demo['redacted_snapshot'] ?? null;
$assert(is_array($demoRedacted) && ($demoRedacted['db_password'] ?? null) === Redact::MASK, 'the redacted snapshot masks db_password');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
