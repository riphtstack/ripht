<?php

declare(strict_types=1);

/**
 * C11 — `Ripht\Unwind`: a control-flow early return settles as `Completed`, not
 * `Threw`, and a genuine throw is still `Threw` (the sanctioned signal did not
 * broaden the fault catch).
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c11_unwind -- --test-threads=1
 *   ./target/debug/run_php php/tests/c11_unwind.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completed;
use Ripht\Contract\Context;
use Ripht\Contract\Threw;
use Ripht\Runtime\Runtime;
use Ripht\Unwind;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** A marker object, to prove any value (not just a scalar) rides the Unwind. */
$token = new \stdClass();
$token->tag = 'unwound';

/**
 * A) A direct `throw new Unwind($v)` settles as `Completed($v)` — same outcome as
 *    returning `$v`, never `Threw`. B) An Unwind thrown from DEEP in a call tree
 *    unwinds straight to the supervision frame, so the early return needs no return
 *    threaded through the intermediate frames. C) `Unwind(null)` is still a success.
 *    D) A real throw beside them is still `Threw` — the catch is ordered so `Unwind`
 *    never swallows a genuine fault.
 */
$deep = static function (): never {
    /** Two frames down; the Unwind still lands at the frame, not here. */
    $inner = static function (): never {
        throw new Unwind('from-the-depths');
    };
    $inner();
};

$results = new Runtime()->run(static fn (Context $c): array => $c->parallel([
    static fn (Context $x): string => throw new Unwind('early'),
    static fn (Context $x): mixed => $deep(),
    static fn (Context $x): mixed => throw new Unwind(null),
    static fn (Context $x): \stdClass => throw new Unwind($token),
    static fn (Context $x): string => throw new \RuntimeException('a real fault'),
]));

$assert(
    $results[0] instanceof Completed && $results[0]->value === 'early',
    'a direct Unwind settles as Completed carrying its value',
);
$assert(
    $results[1] instanceof Completed && $results[1]->value === 'from-the-depths',
    'an Unwind thrown deep in a call tree unwinds to the supervision frame as Completed',
);
$assert(
    $results[2] instanceof Completed && $results[2]->value === null,
    'Unwind(null) is a success, not a fault',
);
$assert(
    $results[3] instanceof Completed && $results[3]->value === $token,
    'an Unwind carries any value, including an object, back as Completed',
);
$assert(
    $results[4] instanceof Threw && $results[4]->class === 'RuntimeException',
    'a genuine throw is still Threw — the Unwind catch did not broaden the fault path',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
