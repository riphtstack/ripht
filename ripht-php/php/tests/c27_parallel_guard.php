<?php

declare(strict_types=1);

/**
 * C27 — the fan-out methods fail loud outside a scheduled fiber. `parallel` and
 * `parallelProcess` both suspend the calling fiber until their works settle, so with no
 * current fiber there is nothing to suspend and nothing would ever fill the results. Each
 * must throw `LogicException` rather than hand back a list of never-filled `null`s typed
 * as outcomes.
 *
 * The Context is held outside any fiber the plainest way the public surface allows: it is
 * captured inside `Runtime::run` and called after `run` returns, when the root fiber has
 * finished and the caller is back on the main stack.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c27_parallel_guard -- --test-threads=1
 *   ./target/debug/run_php php/tests/c27_parallel_guard.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Fixtures\Adder;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** @var ?Context $escaped */
$escaped = null;
new Runtime()->run(static function (Context $c) use (&$escaped): void {
    $escaped = $c;
});
$assert($escaped instanceof Context, 'setup: a Context escaped Runtime::run');
$assert(\Fiber::getCurrent() === null, 'setup: the caller is outside any fiber');

/**
 * Describe what a call returned or threw, so a red case names the actual behavior.
 *
 * @param callable(): mixed $call
 * @return array{threw: ?\Throwable, returned: string}
 */
$observe = static function (callable $call): array {
    try {
        return ['threw' => null, 'returned' => json_encode($call(), JSON_THROW_ON_ERROR)];
    } catch (\Throwable $thrown) {
        return ['threw' => $thrown, 'returned' => ''];
    }
};

/* ---- parallel_process_outside_a_fiber_throws ------------------------------------ */
if ($escaped instanceof Context) {
    $context = $escaped;
    $seen = $observe(static fn (): array => $context->parallelProcess([new Adder(1, 2), new Adder(3, 4)]));
    $threw = $seen['threw'];
    $assert(
        $threw instanceof \LogicException,
        'parallel_process_outside_a_fiber_throws: expected LogicException, got '
            . ($threw === null ? "a return of {$seen['returned']}" : $threw::class),
    );
    $assert(
        $threw !== null && $threw->getMessage() === 'Context::parallelProcess must run inside a scheduled fiber',
        'parallel_process_outside_a_fiber_throws: the message names parallelProcess and the fiber requirement',
    );

    /* ---- parallel_outside_a_fiber_throws ---------------------------------------- */
    $seen = $observe(static fn (): array => $context->parallel([static fn (Context $x): int => 1]));
    $threw = $seen['threw'];
    $assert(
        $threw instanceof \LogicException,
        'parallel_outside_a_fiber_throws: expected LogicException, got '
            . ($threw === null ? "a return of {$seen['returned']}" : $threw::class),
    );
    $assert(
        $threw !== null && $threw->getMessage() === 'Context::parallel must run inside a scheduled fiber',
        'parallel_outside_a_fiber_throws: the message names parallel and the fiber requirement',
    );
}

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
