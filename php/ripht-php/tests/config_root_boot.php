<?php

declare(strict_types=1);

/**
 * Config root-boot wiring. `Runtime::run` boots the `main` app at the ROOT exactly as a
 * crossing boots its app: the boot file's env closure builds the base env from a `Boot`,
 * and `$main` runs under a scope carrying it. The `Boot` is assembled by the ONE shared
 * `FactsBuilder` — the same builder a crossing uses — so root facts and crossing facts
 * are identical by construction, not by coincidence.
 *
 *  - ROOT BASE ENV: a Runtime with apps builds a base env at root; `$main` resolves it via
 *    `carried()`, and a value from `main`'s config slice shows up typed in it.
 *  - CHILD OVERRIDE: a child scope overrides the base env via `withCarried`; the override
 *    wins for its subtree and the root base is untouched.
 *  - NO APPS → BARE: a Runtime with no apps runs `$main` bare, `carried()` null.
 *  - STRICT DETERMINISM: the SAME app's `Boot` is IDENTICAL field-for-field at root boot
 *    and at a crossing (deterministic in-process mode), proving the single FactsBuilder is
 *    the determinism enforcer.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/config_root_boot.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Boot;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\ConfigEnv;
use Ripht\Fixtures\ReportsFacts;
use Ripht\Outcome\Completed;
use Ripht\Outcome\Refused;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** The same app for both runtimes below — identical inputs are what make the facts equal. */
$apps = Apps::single(new AppEntry(__DIR__ . '/fixtures/boot/config.php', config: ['label' => 'root-boot']));

/** Real-spawn-mode runtime with the config app: root-boot fires and builds the base env. */
$rooted = static fn (): Runtime => new Runtime(apps: $apps);

/** The same app under a DETERMINISTIC runtime, so `runProcess` takes the fast in-process crossing. */
$deterministic = static fn (): Runtime => new Runtime(deterministic: true, apps: $apps);

/**
 * 1) ROOT BASE ENV + 2) CHILD OVERRIDE: one root-boot run proves the root carries a base
 *    env built from the config slice, a child scope shadows it for its own subtree, and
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
$assert($rootBoot['rootLabel'] === 'root-boot', 'root-boot builds a base env; a config-slice value shows up typed in it (label)');
$assert($rootBoot['childLabel'] === 'child-override', 'a child scope overrides the base env via withCarried; the override wins for its subtree');
$assert($rootBoot['rootAfterChild'] === 'root-boot', 'the root base env is untouched by the child override');
$rootFacts = $rootBoot['facts'];
$assert($rootFacts instanceof Boot, 'the env closure received a Boot at root boot');

/** 3) NO APPS → BARE: with no apps, $main runs bare and carried() is null. */
$bare = new Runtime()->run(static fn (Context $c): mixed => $c->carried());
$assert($bare === null, 'a Runtime without apps runs $main bare — carried() is null');

/**
 * 4) STRICT DETERMINISM: obtain the SAME app's facts once from root-boot (above) and once
 *    from a crossing, and assert the FULL Boot equal — buildFingerprint, cwd, envVars,
 *    config, os, and arch. `==` on the two
 *    objects is a field-for-field structural compare; `!==` proves they are genuinely two
 *    separate builds, so equality is by construction rather than by shared reference.
 */
$forkOutcome = $deterministic()->run(static fn (Context $c): Completion|Refused => $c->runProcess(new ReportsFacts()));
$assert($forkOutcome instanceof Completed, 'the facts-reporting Runnable crossed and returned a Completed');
/** The far `Boot` crosses back as its public fields, as from a real child; rebuild it here. */
$forkFields = $forkOutcome instanceof Completed ? $forkOutcome->value : null;
$forkFacts = is_array($forkFields) ? new Boot(...$forkFields) : null;
$assert($forkFacts instanceof Boot, 'the crossing returned the far Boot');
$assert(
    $rootFacts instanceof Boot && $forkFacts instanceof Boot && $rootFacts == $forkFacts,
    'STRICT: root-boot and crossing Boot are IDENTICAL field-for-field (full-struct ==)',
);
$assert(
    $rootFacts !== $forkFacts,
    'the two facts are separate builds (distinct instances) — equality is by construction, not identity',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
