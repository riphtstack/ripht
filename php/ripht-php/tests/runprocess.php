<?php

declare(strict_types=1);

/**
 * Context::runProcess(Runnable): real cross-process EXECUTION in a FRESH
 * re-exec'd sibling process (no parent heap). The unit is projected, a sibling is
 * spawned by the `ripht_process_run` native, the child loads the app's boot file,
 * builds the far env, rehydrates the Runnable through the app's Registry (gated),
 * runs it, and projects its Completion back. A named
 * override that will not cross a fork is Refused parent-side (no process spawned); an
 * unlisted Runnable is Refused child-side. The calling fiber parks while the sibling
 * works. Nothing the caller binds fiber-locally reaches the far unit, spawned or
 * in-process.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/runprocess.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Outcome\Completed;
use Ripht\Contract\Context;
use Ripht\Outcome\Refused;
use Ripht\Outcome\Threw;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\Boom;
use Ripht\Fixtures\CrossesAgain;
use Ripht\Fixtures\LocalOnly;
use Ripht\Fixtures\NeedsDoubler;
use Ripht\Fixtures\NeedsMultiplier;
use Ripht\Fixtures\Note;
use Ripht\Fixtures\ReadsNote;
use Ripht\Fixtures\Probe;
use Ripht\Fixtures\ReportsProbe;
use Ripht\Fixtures\SlowAdder;
use Ripht\Fixtures\Unlisted;
use Ripht\Runtime\Runtime;
use Ripht\Time;


$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$parentPid = getmypid() ?: 0;
/**
 * One app for the whole stage: its boot file supplies the far allowlist (its Registry)
 * and the env, and its config slice carries a multiplier factor.
 */
$apps = Apps::single(new AppEntry(__DIR__ . '/fixtures/boot/app.php', config: ['factor' => 10]));
$runtime = static fn (): Runtime => new Runtime(apps: $apps);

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

/** 3) CHILD-SIDE refusal: an undeclared Runnable is Refused by the app's Registry, never run. */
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
 * 6) The app's env closure built the far env from the Boot and its config slice, and a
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
    'the app-built env supplies the Doubler far-side (21*2)',
);
$assert(
    $env['multiplier'] instanceof Completed && $env['multiplier']->value === 30,
    'the config slice crossed as data: the Multiplier factor (10) applied (3*10)',
);
$assert(
    $env['noteless'] instanceof Completed && $env['noteless']->value === 'none',
    'with no crossed Note the env merges nothing',
);
$assert(
    $env['noted'] instanceof Completed && $env['noted']->value === 'crossed-hello',
    'a named crossed override reaches the env closure and is merged onto the far env',
);

/**
 * 7) Fiber-local bindings never cross: the caller binds the probe, and the far unit
 *    sees it unbound, whether it runs in a spawned sibling or in-process under the
 *    deterministic runtime.
 */
$probe = static fn (Runtime $mode): array => $mode->run(
    static fn (Context $c): array => new Probe('caller')->bound(static fn (): array => [
        'caller' => Probe::current()?->label,
        'far' => $c->runProcess(new ReportsProbe()),
    ]),
);
$probes = [
    'deterministic' => $probe(new Runtime(deterministic: true, apps: $apps)),
    'real' => $probe($runtime()),
];
$farSides = [];
foreach ($probes as $mode => $seen) {
    $far = $seen['far'];
    $farSides[$mode] = $far instanceof Completed ? $far->value : $far::class;
    $assert($seen['caller'] === 'caller', "{$mode}: the caller sees its own binding");
    $assert($farSides[$mode] === ['bound' => false, 'found' => null], "{$mode}: the far unit sees the probe unbound");
}
$assert($farSides['deterministic'] === $farSides['real'], 'the in-process crossing matches the spawned one');

/**
 * 8) A child declares the app it was booted from, so a unit running there crosses again: the
 *    grandchild runs in a third process, spawned or in-process alike.
 */
foreach (['deterministic' => new Runtime(deterministic: true, apps: $apps), 'real' => $runtime()] as $mode => $nesting) {
    $nested = $nesting->run(static fn (Context $c): mixed => $c->runProcess(new CrossesAgain()));
    $value = $nested instanceof Completed && is_array($nested->value) ? $nested->value : [];
    $inner = is_array($value['inner'] ?? null) ? $value['inner'] : [];
    $assert(($inner['sum'] ?? null) === 3, "{$mode}: a unit in a child crosses again and its grandchild answers (1+2): " . json_encode($value['inner'] ?? $nested::class));
    if ($mode === 'real') {
        $assert(!in_array($inner['pid'] ?? 0, [0, $parentPid, $value['pid'] ?? 0], true), 'real: the grandchild is a third process');
    }
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
