<?php

declare(strict_types=1);

/**
 * C2 — config secrets: the `secretKeys` carry + the `Redact` egress utility + the runnable
 * resolver example. `secretKeys` is a SEPARATE carried manifest (egress/redaction metadata),
 * NOT a `ReproducingFacts` field: the comproot never reads it. It is threaded Runtime →
 * Context like `configSnapshot`, and crosses BESIDE `config_snapshot` in the fork init frame
 * so a fork child's future traces can redact too. C2 ships the carry + a tested pure redact
 * utility; the resolver machinery itself is deferred to a future `ripht-config` lib.
 *
 *  - REDACT: `Redact::apply` masks each listed key, leaves the rest, preserves key order,
 *    and never masks a non-listed key.
 *  - CARRY: `ProcessCodec::encodeInit` carries `secret_keys` immediately beside
 *    `config_snapshot`; a Context threads its `secretKeys` immutably to derived scopes; a
 *    deterministic `runProcess` with `secretKeys` set still Completes.
 *  - NOT A FACT: `ReproducingFacts` has NO `secretKeys` field — config crosses as a fact,
 *    the secret manifest does not.
 *  - EXAMPLE: the runnable resolver example layers/interpolates a snapshot, the comproot
 *    types it into an Env, a config-derived value surfaces, and `Redact` masks the secret.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c16_config_secrets -- --test-threads=1
 *   ./target/debug/run_php php/tests/c16_config_secrets.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Config\Redact;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\AppComproot;
use Ripht\Fixtures\ConfigComproot;
use Ripht\Fixtures\ReportsFacts;
use Ripht\Fork\ReproducingFacts;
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

$autoloadPath = __DIR__ . '/../vendor/autoload.php';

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
$initJson = ProcessCodec::encodeInit('/app/autoload.php', 'App\\Root', ['db' => 'x', 'factor' => 10], ['db', 'token'], $wire, []);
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
 * 3) CARRY — threading: a Context stores the manifest it was built with and copies it
 *    immutably onto every derived scope (like configSnapshot). This is the only observable
 *    point of the carry, since by design there is no active far-side reader.
 */
$root = new ConcreteContext(new Scheduler(true), secretKeys: ['alpha', 'beta']);
$child = $root->child();
$secretKeysProp = new ReflectionProperty(ConcreteContext::class, 'secretKeys');
$assert($secretKeysProp->getValue($root) === ['alpha', 'beta'], 'a Context stores the secretKeys manifest it was constructed with');
$assert($secretKeysProp->getValue($child) === ['alpha', 'beta'], 'a derived scope inherits the secretKeys manifest immutably (copied down)');

/**
 * 4) CARRY — end to end: a deterministic runProcess with secretKeys set on the Runtime still
 *    Completes; the manifest rides the real init frame without disturbing the crossing.
 */
$crossing = new Runtime(
    deterministic: true,
    registry: new AppComproot()->registry(),
    comprootClass: AppComproot::class,
    configSnapshot: ['factor' => 10],
    secretKeys: ['factor'],
    autoloadPath: $autoloadPath,
)->run(static fn (Context $c): Completion|Refused => $c->runProcess(new Adder(20, 22)));
$assert(
    $crossing instanceof Completed && is_array($crossing->value) && ($crossing->value['sum'] ?? null) === 42,
    'a deterministic runProcess with secretKeys set still Completes (the carry rides the real init unharmed)',
);

/**
 * 5) NOT A FACT: the config crosses as data (facts.config), but `ReproducingFacts` has NO
 *    secretKeys field — the manifest is egress metadata, never a fact the comproot reads.
 */
$factsOut = new Runtime(
    deterministic: true,
    registry: new ConfigComproot()->registry(),
    comprootClass: ConfigComproot::class,
    configSnapshot: ['label' => 'secret-demo'],
    secretKeys: ['label'],
    autoloadPath: $autoloadPath,
)->run(static fn (Context $c): Completion|Refused => $c->runProcess(new ReportsFacts()));
$facts = $factsOut instanceof Completed ? $factsOut->value : null;
$assert($facts instanceof ReproducingFacts, 'the crossing returned the far ReproducingFacts');
$assert($facts instanceof ReproducingFacts && $facts->config === ['label' => 'secret-demo'], 'the config snapshot crossed as a fact (facts.config)');
$assert(
    property_exists(ReproducingFacts::class, 'secretKeys') === false,
    'ReproducingFacts has NO secretKeys field — the manifest is NOT a fact the comproot can read',
);

/**
 * 6) EXAMPLE: the runnable resolver example produces a snapshot the comproot types into an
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
