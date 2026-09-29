<?php

declare(strict_types=1);

/**
 * C14 — the testing foundation. Testing is first-class here without a test framework: the
 * seams production already uses ARE the test surface, plus one new mechanism.
 *
 *  - IN-PROCESS FORK MODE: under a DETERMINISTIC runtime, `runProcess` runs the
 *    byte-identical logical crossing on the current scheduler as a coroutine instead of
 *    spawning an OS sibling — project → v7 codec round-trip → fingerprint verify →
 *    Registry allowlist → comproot-built far Env → run. A forged fingerprint and an
 *    unlisted class still refuse in-process, because the SAME `ForkCore` runs both paths.
 *  - DETERMINISTIC REPRODUCIBILITY: the same deterministic run twice is identical.
 *  - FAKE-VIA-withCarried: a unit resolves a fake dependency from the carried Env — the
 *    exact override production dispatches through, no mock framework.
 *  - ASSERT-ON-Completion: the thin `Ripht\Testing\Outcome` helper over real completions.
 *  - CLOSED-BY-DEFAULT: a real outbound `Net::connect` refuses under a deterministic
 *    runtime (a HostFault), so an un-fixtured effect fails loudly instead of escaping;
 *    Io over a fixture socketpair is allowed.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c14_testing -- --test-threads=1
 *   ./target/debug/run_php php/tests/c14_testing.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\AppComproot;
use Ripht\Fixtures\AppEnv;
use Ripht\Fixtures\Boom;
use Ripht\Fixtures\Doubler;
use Ripht\Fixtures\Multiplier;
use Ripht\Fixtures\NeedsMultiplier;
use Ripht\Fixtures\Note;
use Ripht\Fixtures\ReadsNote;
use Ripht\Fixtures\Unlisted;
use Ripht\Io;
use Ripht\Net;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Completed;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Refused;
use Ripht\Outcome\Threw;
use Ripht\Runtime\ForkCore;
use Ripht\Runtime\ProcessCodec;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Testing\Outcome;
use Ripht\Time;
use Ripht\Wire;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};
/** Whether a probe threw a `\LogicException` — the Outcome helper's mismatch signal. */
$threwLogic = static function (callable $probe): bool {
    try {
        $probe();

        return false;
    } catch (\LogicException) {
        return true;
    }
};

$parentPid = getmypid() ?: 0;
$autoloadPath = __DIR__ . '/../vendor/autoload.php';

/**
 * A DETERMINISTIC runtime carrying the same fork inputs c55 uses — the comproot supplies
 * the far allowlist, the config snapshot carries the multiplier factor, and the autoload
 * path lets the in-process crossing re-locate the fixtures. Deterministic, so `runProcess`
 * takes the in-process path instead of an OS spawn.
 */
$deterministic = static fn (): Runtime => new Runtime(
    deterministic: true,
    registry: new AppComproot()->registry(),
    comprootClass: AppComproot::class,
    configSnapshot: ['factor' => 10],
    autoloadPath: $autoloadPath,
);

/**
 * 1) IN-PROCESS FORK MODE: a Registry-allowlisted Runnable returns a real Completion
 *    WITHOUT an OS spawn — it ran in THIS process (same pid), yet went through the real
 *    crossing: the comproot-built Env supplies the config-derived Multiplier, and a named
 *    crossed Note reaches the far Env.
 */
$inproc = $deterministic()->run(static function (Context $c): array {
    return [
        'ok' => $c->runProcess(new Adder(20, 22)),
        'multiplier' => $c->runProcess(new NeedsMultiplier(3)),
        'noted' => $c->runProcess(new ReadsNote(), [new Note('crossed-hello')]),
    ];
});
$ok = $inproc['ok'];
$assert($ok instanceof Completed && is_array($ok->value) && $ok->value['sum'] === 42, 'in-process runProcess returns a real Completed (20+22)');
$assert($ok instanceof Completed && is_array($ok->value) && $ok->value['pid'] === $parentPid, 'it ran IN-PROCESS (same pid) — no OS spawn');
$assert(
    $inproc['multiplier'] instanceof Completed && $inproc['multiplier']->value === 30,
    'the config snapshot crossed as data in-process: the Multiplier factor (10) applied (3*10)',
);
$assert(
    $inproc['noted'] instanceof Completed && $inproc['noted']->value === 'crossed-hello',
    'a named crossed override reaches the comproot-built far Env in-process',
);

/**
 * 2) The in-process path runs the REAL fingerprint verify. Project a legit wire, forge its
 *    `fp`, and hand the init straight to the shared `ForkCore` (the exact core the
 *    in-process path calls): it refuses at rehydrate before the Runnable is constructed.
 */
$deterministic()->run(static function (Context $c) use ($assert, $autoloadPath): void {
    $forgedWire = Wire::project(new Adder(1, 2));
    $forgedWire['fp'] = str_repeat('00', 32);
    $forged = ForkCore::produce([
        'protocol' => ProcessCodec::PROTOCOL,
        'autoload_path' => $autoloadPath,
        'comproot_class' => AppComproot::class,
        'config_snapshot' => ['factor' => 10],
        'runnable_wire' => $forgedWire,
        'crossed_wire' => [],
    ], $c);
    $assert(
        $forged instanceof Refused && $forged->reason === 'fingerprint_invalid',
        'a forged fp is Refused(fingerprint_invalid) in-process — fp verify runs in the shared core',
    );
});

/**
 * 3) The in-process path runs the REAL allowlist: an undeclared Runnable is Refused
 *    child-side (in-process), never constructed or run.
 */
$unlisted = $deterministic()->run(static fn (Context $c): Completion|Refused => $c->runProcess(new Unlisted()));
$assert(
    $unlisted instanceof Refused && $unlisted->reason === 'undeclared',
    'an unlisted Runnable is Refused(undeclared) in-process — the allowlist runs',
);

/**
 * 4) DETERMINISTIC REPRODUCIBILITY: the same deterministic run twice yields identical
 *    ordering, timing, and results. Virtual time fires the three timers in due order and
 *    the virtual clock lands at the same instant every run.
 */
$deterministicRun = static function (): array {
    return Runtime::deterministic()->run(static function (Context $c): array {
        $order = [];
        $c->parallel([
            static function (Context $x) use (&$order): void {
                Time::sleep(0.03);
                $order[] = 'c';
            },
            static function (Context $x) use (&$order): void {
                Time::sleep(0.01);
                $order[] = 'a';
            },
            static function (Context $x) use (&$order): void {
                Time::sleep(0.02);
                $order[] = 'b';
            },
        ]);

        return ['order' => $order, 'nowNs' => Scheduler::current()->now()];
    });
};
$run1 = $deterministicRun();
$run2 = $deterministicRun();
$assert($run1 === $run2, 'the same deterministic run twice is identical (ordering + timing + results)');
$assert($run1['order'] === ['a', 'b', 'c'], 'deterministic virtual time fires timers in due order');

/**
 * 5) FAKE-VIA-withCarried: build the far Env with a FAKE Multiplier(99), carry it on the
 *    scope, and dispatch the unit under it — the EXACT override seam production uses. The
 *    unit resolves the fake from `AppEnv::of($context)` and the outcome reflects it (2*99).
 */
$faked = new Runtime()->run(static function (Context $c): Completion {
    $fakeEnv = new AppEnv(new Doubler(), new Multiplier(99), null);
    $scope = $c->withCarried($fakeEnv);
    $unit = new NeedsMultiplier(2);

    return $scope->parallel([static fn (Context $x): mixed => $unit($x)])[0];
});
$assert($faked instanceof Completed && $faked->value === 198, 'a unit resolves the FAKE Multiplier(99) from the carried Env (2*99) — the production override path');

/**
 * 6) CLOSED-BY-DEFAULT GUARD: a real outbound connect refuses under a deterministic
 *    runtime, surfacing as a HostFault — not a real connection. Io over an in-process
 *    fixture socketpair is allowed.
 */
$guard = Runtime::deterministic()->run(static function (Context $c): array {
    return $c->parallel([
        static fn (Context $x): mixed => Net::connect('example.com', 80),
    ]);
});
$guardC = $guard[0];
$assert($guardC instanceof HostFault, 'deterministic Net::connect refuses as a HostFault (closed-by-default), never a real connection');

$fixtureIo = Runtime::deterministic()->run(static function (Context $c): array {
    return $c->parallel([
        static function (Context $x): string {
            $pipe = Scheduler::current()->pipe();
            Io::write($pipe['write'], 'fixture-bytes');

            return Io::read($pipe['read']);
        },
    ]);
});
$assert(
    $fixtureIo[0] instanceof Completed && $fixtureIo[0]->value === 'fixture-bytes',
    'Io over a fixture socketpair is allowed in deterministic mode',
);

/**
 * 7) ASSERT-ON-Completion: the thin Outcome helper over real, typed completions from
 *    `parallel`. It accepts a matching outcome and throws a `\LogicException` naming the
 *    mismatch otherwise.
 */
$completions = new Runtime()->run(static function (Context $c): array {
    return $c->parallel([
        static fn (Context $x): int => 7,
        static fn (Context $x): mixed => throw new \RuntimeException('nope'),
    ]);
});
$okC = $completions[0];
$threwC = $completions[1];

$assert(!$threwLogic(static fn () => Outcome::assertOk($okC)), 'Outcome::assertOk passes on a Completed');
$assert(Outcome::value($okC) === 7, 'Outcome::value pulls the Completed value');
$assert($threwLogic(static fn () => Outcome::assertOk($threwC)), 'Outcome::assertOk throws on a non-Completed');
$assert($threwC instanceof Threw && !$threwLogic(static fn () => Outcome::assertThrew($threwC, \RuntimeException::class)), 'Outcome::assertThrew accepts the matching thrown class');
$assert($threwLogic(static fn () => Outcome::assertThrew($threwC, \LogicException::class)), 'Outcome::assertThrew rejects a mismatched class');
$assert(!$threwLogic(static fn () => Outcome::assertHostFault($guardC)), 'Outcome::assertHostFault accepts the guard HostFault');

$cancelledPar = Runtime::deterministic()->run(static function (Context $c): array {
    return $c->parallel([
        static function (Context $x): mixed {
            $x->cancel();
            Time::sleep(0.01);

            return 'unreached';
        },
    ]);
});
$cancelledC = $cancelledPar[0];
$assert($cancelledC instanceof Cancelled, 'a self-cancelled unit settles Cancelled');
$assert(!$threwLogic(static fn () => Outcome::assertCancelled($cancelledC, CancelCause::Explicit)), 'Outcome::assertCancelled accepts a Cancelled(Explicit)');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
