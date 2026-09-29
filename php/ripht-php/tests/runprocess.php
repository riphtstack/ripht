<?php

declare(strict_types=1);

/**
 * Context::runProcess(Runnable): real cross-process EXECUTION in a FRESH
 * re-exec'd sibling process (no parent heap). The unit is projected, a sibling is
 * spawned by the `ripht_process_run` native, the child re-locates the app comproot
 * by class-string, rebuilds the base Env, rehydrates the Runnable through the
 * comproot's Registry (gated), runs it, and projects its Completion back. A named
 * override that will not cross a fork is Refused parent-side (no process spawned); an
 * unlisted Runnable is Refused child-side. The calling fiber parks while the sibling
 * works. Nothing the caller binds fiber-locally reaches the far unit, spawned or
 * in-process.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/runprocess.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Outcome\Completed;
use Ripht\Contract\Context;
use Ripht\Outcome\Refused;
use Ripht\Outcome\Threw;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\AppComproot;
use Ripht\Fixtures\Boom;
use Ripht\Fixtures\LocalOnly;
use Ripht\Fixtures\NeedsDoubler;
use Ripht\Fixtures\NeedsMultiplier;
use Ripht\Fixtures\Note;
use Ripht\Fixtures\ReadsNote;
use Ripht\Fixtures\ReportsProbe;
use Ripht\Fixtures\SlowAdder;
use Ripht\Fixtures\Unlisted;
use Ripht\Runtime\Runtime;
use Ripht\Time;

use const Ripht\Fixtures\PROBE;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$parentPid = getmypid() ?: 0;
$autoloadPath = __DIR__ . '/../vendor/autoload.php';

/**
 * One Runtime for the whole stage: the comproot supplies the far allowlist (its
 * Registry), the config snapshot carries a multiplier factor, and the autoload path
 * lets each fresh child re-locate the fixtures.
 */
$runtime = static fn (): Runtime => new Runtime(
    registry: new AppComproot()->registry(),
    comprootClass: AppComproot::class,
    configSnapshot: ['factor' => 10],
    autoloadPath: $autoloadPath,
);

$out = $runtime()->run(static function (Context $c): array {
    return [
        'ok' => $c->runProcess(new Adder(20, 22)),
        'threw' => $c->runProcess(new Boom('cross-boom')),
        'refused' => $c->runProcess(new Unlisted()),
        'parentRefused' => $c->runProcess(new Adder(1, 1), [new LocalOnly()]),
    ];
});

/** 1) A Runnable ran in a REAL fresh sibling process; its Completion returned. */
$ok = $out['ok'];
$assert($ok instanceof Completed, 'runProcess returns a Completed for a returning Runnable');
$assert($ok instanceof Completed && is_array($ok->value) && $ok->value['sum'] === 42, 'the far-side computed the value (20+22)');
$assert($ok instanceof Completed && is_array($ok->value) && $ok->value['pid'] !== $parentPid && $ok->value['pid'] !== 0, 'it ran in a DIFFERENT process');

/** 2) A throw crosses back as Threw with crossed_process provenance. */
$threw = $out['threw'];
$assert($threw instanceof Threw && $threw->class === 'RuntimeException', 'a far-side throw returns as Threw');
$assert($threw instanceof Threw && ($threw->provenance['crossed_process'] ?? false) === true, 'the Threw is marked crossed_process');

/** 3) CHILD-SIDE refusal: an undeclared Runnable is Refused after the comproot's Registry rebuilds, never run. */
$refused = $out['refused'];
$assert($refused instanceof Refused && $refused->reason === 'undeclared', 'an undeclared Runnable is Refused(undeclared) child-side, never run');

/** 4) PARENT-SIDE refusal: a $cross value that will not cross a fork is Refused BEFORE any spawn. */
$parentRefused = $out['parentRefused'];
$assert(
    $parentRefused instanceof Refused && $parentRefused->reason === 'does_not_cross_fork',
    'a crossesFork()-false override is Refused parent-side, before a process is spawned',
);

/**
 * 5) The calling fiber PARKS during the sibling: a ticker makes full progress while a
 *    30ms far-side unit runs, and parallel runs several across processes.
 */
$ticks = 0;
$par = $runtime()->run(static function (Context $c) use (&$ticks): array {
    return $c->parallel([
        static fn (Context $x): mixed => $x->runProcess(new SlowAdder(5, 6)),
        static function (Context $x) use (&$ticks): int {
            for ($i = 0; $i < 5; $i++) {
                Time::sleep(0.001);
                $ticks++;
            }

            return $ticks;
        },
    ]);
});
$crossed = $par[0] instanceof Completed ? $par[0]->value : null;
$assert($crossed instanceof Completed && $crossed->value === 11, 'a far-side unit using its own scheduler returned (5+6)');
$assert($par[1] instanceof Completed && $par[1]->value === 5, 'the ticker completed all five ticks');
$assert($ticks === 5, 'the ticker ran while runProcess parked (the carrier was not blocked)');

/**
 * 6) The comproot built the far Env from ReproducingFacts + the config snapshot, and a
 *    NAMED $cross override crossed and was merged onto it.
 */
$env = $runtime()->run(static function (Context $c): array {
    return [
        'doubler' => $c->runProcess(new NeedsDoubler(21)),
        'multiplier' => $c->runProcess(new NeedsMultiplier(3)),
        'noteless' => $c->runProcess(new ReadsNote()),
        'noted' => $c->runProcess(new ReadsNote(), [new Note('crossed-hello')]),
    ];
});
$assert(
    $env['doubler'] instanceof Completed && $env['doubler']->value === 42,
    'the comproot-built Env supplies the Doubler far-side (21*2)',
);
$assert(
    $env['multiplier'] instanceof Completed && $env['multiplier']->value === 30,
    'the config snapshot crossed as data: the Multiplier factor (10) applied (3*10)',
);
$assert(
    $env['noteless'] instanceof Completed && $env['noteless']->value === 'none',
    'with no crossed Note the comproot merges nothing',
);
$assert(
    $env['noted'] instanceof Completed && $env['noted']->value === 'crossed-hello',
    'a named crossed override reaches the comproot and is merged onto the far Env',
);

/**
 * 7) Fiber-local bindings never cross: the caller binds the probe key, and the far unit
 *    sees it unbound, whether it runs in a spawned sibling or in-process under the
 *    deterministic runtime.
 */
$probe = static fn (Runtime $mode): array => $mode->run(
    static fn (Context $c): array => PROBE->with('caller', static fn (): array => [
        'caller' => PROBE->get(),
        'far' => $c->runProcess(new ReportsProbe()),
    ]),
);
$probes = [
    'deterministic' => $probe(new Runtime(
        deterministic: true,
        registry: new AppComproot()->registry(),
        comprootClass: AppComproot::class,
        configSnapshot: ['factor' => 10],
        autoloadPath: $autoloadPath,
    )),
    'real' => $probe($runtime()),
];
$farSides = [];
foreach ($probes as $mode => $seen) {
    $far = $seen['far'];
    $farSides[$mode] = $far instanceof Completed ? $far->value : $far::class;
    $assert($seen['caller'] === 'caller', "{$mode}: the caller sees its own binding");
    $assert($farSides[$mode] === ['bound' => false, 'found' => null], "{$mode}: the far unit sees the probe key unbound");
}
$assert($farSides['deterministic'] === $farSides['real'], 'the in-process crossing matches the spawned one');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
