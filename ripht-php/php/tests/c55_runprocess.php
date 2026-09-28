<?php

declare(strict_types=1);

/**
 * C5.5 — Context::runProcess(Runnable): real cross-process EXECUTION. A Runnable
 * runs in a forked sibling process (rehydrated far-side through the context's
 * Registry, gated), its Completion projects back, and an ungranted unit is Refused
 * and never runs. The calling fiber parks while the subprocess works.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c55_runprocess -- --test-threads=1
 *   ./target/debug/run_php php/tests/c55_runprocess.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Cancelled;
use Ripht\Contract\Completed;
use Ripht\Contract\Context;
use Ripht\Contract\HostFault;
use Ripht\Contract\Refused;
use Ripht\Contract\Runnable;
use Ripht\Contract\Threw;
use Ripht\Registry;
use Ripht\Runtime\Runtime;
use Ripht\Time;

/** @return array{sum: int, pid: int} */
final readonly class Adder implements Runnable
{
    public function __construct(
        public int $a,
        public int $b,
    ) {}

    /** @return array{sum: int, pid: int} */
    public function __invoke(Context $context): array
    {
        return ['sum' => $this->a + $this->b, 'pid' => getmypid() ?: 0];
    }
}

final readonly class Boom implements Runnable
{
    public function __construct(
        public string $note = 'boom',
    ) {}

    public function __invoke(Context $context): mixed
    {
        throw new \RuntimeException($this->note);
    }
}

/** Uses the far-side scheduler: sleeps in its own Runtime, then returns — proving the child has a real runtime. */
final readonly class SlowAdder implements Runnable
{
    public function __construct(
        public int $a,
        public int $b,
    ) {}

    public function __invoke(Context $context): int
    {
        Time::sleep(0.03);

        return $this->a + $this->b;
    }
}

/** A Runnable whose class the Registry does not declare — must be Refused, never run. */
final readonly class Unlisted implements Runnable
{
    public function __construct(
        public string $marker = 'x',
    ) {}

    public function __invoke(Context $context): string
    {
        return 'should-never-run';
    }
}

/** A far-side dependency a Runnable needs (rebuilt fresh in the child by a bootstrap). */
final class Doubler
{
    public function of(int $n): int
    {
        return $n * 2;
    }
}

/** The consumer's own fault when the far scope carries no Env — never an engine capability fault. */
final class MissingDoubler extends \RuntimeException
{
    public static function notEstablished(): self
    {
        return new self('the far scope carried no Env');
    }
}

/**
 * The consumer-owned far environment: opaque `mixed` to core, typed here. `of()`
 * binds it from the far scope's carried value; with no bootstrap the far `carried()`
 * is null and this raises the consumer error rather than the engine's.
 */
final readonly class Env
{
    public function __construct(
        public Doubler $doubler,
    ) {}

    public static function of(Context $context): self
    {
        $carried = $context->carried();

        return $carried instanceof self
            ? $carried
            : throw MissingDoubler::notEstablished();
    }
}

/** A Runnable that binds a dependency from the far Env — works only when a bootstrap carried it. */
final readonly class NeedsDoubler implements Runnable
{
    public function __construct(
        public int $n,
    ) {}

    public function __invoke(Context $context): int
    {
        return Env::of($context)->doubler->of($this->n);
    }
}

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$parentPid = getmypid() ?: 0;

$registry = new Registry();
$registry->declare(Adder::class);
$registry->declare(Boom::class);
/** Unlisted intentionally NOT declared. */

$out = new Runtime(registry: $registry)->run(static function (Context $c): array {
    return [
        'ok' => $c->runProcess(new Adder(20, 22)),
        'threw' => $c->runProcess(new Boom('cross-boom')),
        'refused' => $c->runProcess(new Unlisted()),
    ];
});

/** 1) A Runnable ran in a real sibling process; its Completion returned. */
$ok = $out['ok'];
$assert($ok instanceof Completed, 'runProcess returns a Completed for a returning Runnable');
$assert($ok instanceof Completed && is_array($ok->value) && $ok->value['sum'] === 42, 'the far-side computed the value (20+22)');
$assert($ok instanceof Completed && is_array($ok->value) && $ok->value['pid'] !== $parentPid && $ok->value['pid'] !== 0, 'it ran in a DIFFERENT process');

/** 2) A throw crosses back as Threw with crossed_process provenance. */
$threw = $out['threw'];
$assert($threw instanceof Threw && $threw->class === 'RuntimeException', 'a far-side throw returns as Threw');
$assert($threw instanceof Threw && ($threw->provenance['crossed_process'] ?? false) === true, 'the Threw is marked crossed_process');

/** 3) An ungranted Runnable is Refused and never ran. */
$refused = $out['refused'];
$assert($refused instanceof Refused && $refused->reason === 'undeclared', 'an undeclared Runnable is Refused(undeclared), never run');

/**
 * 4) The calling fiber PARKS during the subprocess: a ticker makes full progress
 *    while a 30ms far-side unit runs. And parallel runs several across processes.
 */
$ticks = 0;
$slowRegistry = new Registry();
$slowRegistry->declare(SlowAdder::class);
$par = new Runtime(registry: $slowRegistry)->run(static function (Context $c) use (&$ticks): array {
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
 * 5) Far-side capabilities: a Runnable that need()s a capability fails in the fresh
 *    child WITHOUT a bootstrap, and succeeds WHEN a bootstrap rebuilds it far-side.
 */
$capsRegistry = new Registry();
$capsRegistry->declare(NeedsDoubler::class);
$caps = new Runtime(registry: $capsRegistry)->run(static function (Context $c): array {
    $withoutBootstrap = $c->runProcess(new NeedsDoubler(21));
    $withBootstrap = $c->runProcess(
        new NeedsDoubler(21),
        static fn (Context $far): Context => $far->withCarried(new Env(new Doubler())),
    );

    return ['without' => $withoutBootstrap, 'with' => $withBootstrap];
});
$assert(
    $caps['without'] instanceof Threw && $caps['without']->class === 'MissingDoubler',
    'a dependency-needing Runnable fails far-side without a bootstrap (fresh child carries nothing)',
);
$assert(
    $caps['with'] instanceof Completed && $caps['with']->value === 42,
    'a far-side bootstrap carries the dependency so the Runnable binds it (21*2)',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
