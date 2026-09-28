<?php

declare(strict_types=1);

/**
 * C1 — config root-boot wiring. `Runtime::run` now makes the ROOT mirror a fork child: a
 * comproot on the Runtime is invoked at boot to build a base `Env`, and `$main` runs under
 * a scope carrying it. The base `Env` is built from `ReproducingFacts` assembled by the ONE
 * shared `FactsBuilder` — the same builder a fork crossing uses — so root facts and fork
 * facts are identical by construction, not by coincidence.
 *
 *  - ROOT BASE ENV: a comproot Runtime builds a base Env at root; `$main` resolves it via
 *    `carried()`, and a value from the config snapshot shows up typed in it.
 *  - CHILD OVERRIDE: a child scope overrides the base Env via `withCarried`; the override
 *    wins for its subtree and the root base is untouched.
 *  - COMPROOT-LESS → BARE: a Runtime with no comproot runs `$main` bare, `carried()` null.
 *  - STRICT DETERMINISM: the SAME app's `ReproducingFacts` are IDENTICAL field-for-field at
 *    root boot and at a fork crossing (deterministic in-process mode), proving the single
 *    FactsBuilder is the determinism enforcer.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c15_config_root_boot -- --test-threads=1
 *   ./target/debug/run_php php/tests/c15_config_root_boot.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\ConfigComproot;
use Ripht\Fixtures\ConfigEnv;
use Ripht\Fixtures\ReportsFacts;
use Ripht\Fork\ReproducingFacts;
use Ripht\Outcome\Completed;
use Ripht\Outcome\Refused;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$autoloadPath = __DIR__ . '/../vendor/autoload.php';

/** The same fork inputs for both runtimes below — identical inputs are what make the facts equal. */
$config = ['label' => 'root-boot'];

/** Real-spawn-mode runtime with the config comproot: root-boot fires and builds the base Env. */
$rooted = static fn (): Runtime => new Runtime(
    registry: new ConfigComproot()->registry(),
    comprootClass: ConfigComproot::class,
    configSnapshot: $config,
    autoloadPath: $autoloadPath,
);

/** The same inputs under a DETERMINISTIC runtime, so `runProcess` takes the fast in-process crossing. */
$deterministic = static fn (): Runtime => new Runtime(
    deterministic: true,
    registry: new ConfigComproot()->registry(),
    comprootClass: ConfigComproot::class,
    configSnapshot: $config,
    autoloadPath: $autoloadPath,
);

/**
 * 1) ROOT BASE ENV + 2) CHILD OVERRIDE: one root-boot run proves the root carries a base
 *    Env built from the config snapshot, a child scope shadows it for its own subtree, and
 *    the root base survives the child untouched.
 */
$rootBoot = $rooted()->run(static function (Context $c): array {
    $rootEnv = ConfigEnv::of($c);
    $child = $c->withCarried(new ConfigEnv($rootEnv->facts, 'child-override'));

    return [
        'rootLabel' => $rootEnv->label,
        'childLabel' => ConfigEnv::of($child)->label,
        'rootAfterChild' => ConfigEnv::of($c)->label,
        'facts' => $rootEnv->facts,
    ];
});
$assert($rootBoot['rootLabel'] === 'root-boot', 'root-boot builds a base Env; a config-snapshot value shows up typed in it (label)');
$assert($rootBoot['childLabel'] === 'child-override', 'a child scope overrides the base Env via withCarried; the override wins for its subtree');
$assert($rootBoot['rootAfterChild'] === 'root-boot', 'the root base Env is untouched by the child override');
$rootFacts = $rootBoot['facts'];
$assert($rootFacts instanceof ReproducingFacts, 'the comproot received ReproducingFacts at root boot');

/** 3) COMPROOT-LESS → BARE: with no comproot, $main runs bare and carried() is null. */
$bare = new Runtime()->run(static fn (Context $c): mixed => $c->carried());
$assert($bare === null, 'a comproot-less Runtime runs $main bare — carried() is null (the no-comproot mode)');

/**
 * 4) STRICT DETERMINISM: obtain the SAME app's facts once from root-boot (above) and once
 *    from a fork crossing, and assert the FULL ReproducingFacts equal — buildFingerprint,
 *    cwd, envVars, config, appRoot, os, and arch — not merely appRoot. `==` on the two
 *    objects is a field-for-field structural compare; `!==` proves they are genuinely two
 *    separate builds, so equality is by construction rather than by shared reference.
 */
$forkOutcome = $deterministic()->run(static fn (Context $c): Completion|Refused => $c->runProcess(new ReportsFacts()));
$assert($forkOutcome instanceof Completed, 'the facts-reporting Runnable crossed and returned a Completed');
$forkFacts = $forkOutcome instanceof Completed ? $forkOutcome->value : null;
$assert($forkFacts instanceof ReproducingFacts, 'the crossing returned the far ReproducingFacts');
$assert(
    $rootFacts instanceof ReproducingFacts && $forkFacts instanceof ReproducingFacts && $rootFacts == $forkFacts,
    'STRICT: root-boot and fork ReproducingFacts are IDENTICAL field-for-field (full-struct ==)',
);
$assert(
    $rootFacts !== $forkFacts,
    'the two facts are separate builds (distinct instances) — equality is by construction, not identity',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
