<?php

declare(strict_types=1);

/**
 * C19 — `Threw` carries captured `file:line` backtrace frames, taken AT THE CATCH, and those
 * frames cross a far-side crossing. Frames are RAW data for the consumer's fault classifier/
 * trace, never a classified fault, and the mechanism never redacts them (consumer-egress, the
 * same axis as `Threw.message`). Frames are STRUCTURE-ONLY — `{file, line, function}`, no
 * argument values — so they are strictly less sensitive than the message.
 *
 *  - LOCAL CATCH: a unit body throws → the returned `Threw` carries non-empty frames whose
 *    first frame is the real throw site (this file's basename + a plausible line).
 *  - CROSSES THE WIRE: a deterministic in-process crossing (`runProcess` → `crossInProcess`
 *    → `ForkCore` → the far unit throws) returns a `Threw` still carrying frames captured
 *    far-side; and the v7 reply codec (`encodeCompletion`→`decodeReply`) round-trips frames
 *    verbatim — the honest encode/decode proof (the deterministic path codecs the INIT, not
 *    the reply, so the reply wire is proven directly here, and end-to-end by c55's real spawn).
 *  - DEPTH CAP: a deep recursive throw is truncated to `Threw::MAX_FRAMES`.
 *  - `err()` INTACT: still `Class: message`, no frames leaked in.
 *  - BACK-COMPAT: a `Threw` built with no frames arg has `frames === []` and still works.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c19_threw_trace -- --test-threads=1
 *   ./target/debug/run_php php/tests/c19_threw_trace.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\AppComproot;
use Ripht\Fixtures\Boom;
use Ripht\Outcome\Refused;
use Ripht\Outcome\Threw;
use Ripht\Runtime\ProcessCodec;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$autoloadPath = __DIR__ . '/../vendor/autoload.php';

/**
 * 1) LOCAL CATCH: a unit body throwing in-process settles as `Threw`, and the catch captured
 *    the throw site as frame 0 — the exact `throw` line in THIS file.
 */
$local = Runtime::deterministic()->run(static function (Context $c): Completion {
    return $c->parallel([
        static function (Context $x): mixed {
            throw new \RuntimeException('local-boom');
        },
    ])[0];
});
$assert($local instanceof Threw, 'a local throw settles as Threw');
$assert($local instanceof Threw && $local->frames !== [], 'a local Threw carries non-empty frames');
$assert(
    $local instanceof Threw && basename($local->frames[0]['file']) === 'c19_threw_trace.php',
    'frames[0] is the real throw-site file (this test script)',
);
$assert($local instanceof Threw && $local->frames[0]['line'] > 0, 'frames[0] carries a plausible throw-site line');

/** 4) `err()` INTACT: the class:message shape is unchanged; no frame leaked into it. */
$assert($local instanceof Threw && $local->err() === 'RuntimeException: local-boom', 'err() is still Class: message (no frames leaked in)');

/**
 * 2a) CROSSES THE WIRE (far-side capture): a deterministic in-process crossing runs the SAME
 *     `ForkCore` a real spawn does; the far unit's throw is caught far-side and the resulting
 *     `Threw` carries frames whose first frame is the far-side throw site (the Boom fixture).
 */
$deterministic = static fn (): Runtime => new Runtime(
    deterministic: true,
    registry: new AppComproot()->registry(),
    comprootClass: AppComproot::class,
    configSnapshot: ['factor' => 10],
    autoloadPath: $autoloadPath,
);
$crossed = $deterministic()->run(static fn (Context $c): Completion|Refused => $c->runProcess(new Boom('cross-boom')));
$assert($crossed instanceof Threw, 'a far-side throw crosses back as Threw (in-process)');
$assert($crossed instanceof Threw && $crossed->class === 'RuntimeException', 'the crossed Threw preserves the throwable class');
$assert($crossed instanceof Threw && $crossed->frames !== [], 'the crossed Threw carries frames captured far-side');
$assert(
    $crossed instanceof Threw && basename($crossed->frames[0]['file']) === 'Boom.php',
    'frames[0] is the far-side throw site (the Boom fixture)',
);

/**
 * 2b) CROSSES THE WIRE (reply codec): the v7 reply body serializes frames OUT and rehydrates
 *     them IN verbatim. The deterministic path above round-trips the INIT frame, not the reply,
 *     so the reply wire is proven directly here; c55's real spawn proves it end-to-end.
 */
$origin = new Threw(
    'RuntimeException',
    'wire-boom',
    ['contract_violation' => false, 'crossed_process' => true],
    'id-w',
    1,
    2,
    [
        ['file' => '/app/Foo.php', 'line' => 42, 'function' => 'bar'],
        ['file' => '/app/Baz.php', 'line' => 7, 'function' => 'qux'],
    ],
);
$rehydrated = ProcessCodec::decodeReply(ProcessCodec::encodeCompletion($origin), 'id-w', 1, 2);
$assert(
    $rehydrated instanceof Threw && $rehydrated->frames === $origin->frames,
    'encodeCompletion→decodeReply round-trips frames verbatim (the v7 reply wire)',
);

/**
 * 3) DEPTH CAP: a deep recursive throw produces more raw levels than the cap, so the captured
 *    list is truncated to `Threw::MAX_FRAMES` — the innermost, throw-proximate frames kept.
 */
$deepThrew = Runtime::deterministic()->run(static function (Context $c): Completion {
    return $c->parallel([
        static function (Context $x): mixed {
            $recurse = static function (int $n) use (&$recurse): void {
                if ($n <= 0) {
                    throw new \RuntimeException('deep-boom');
                }
                /** @var callable(int): void $recurse */
                $recurse($n - 1);
            };
            $recurse(200);

            return null;
        },
    ])[0];
});
$assert($deepThrew instanceof Threw, 'a deep recursive throw settles as Threw');
$assert(
    $deepThrew instanceof Threw && count($deepThrew->frames) <= Threw::MAX_FRAMES,
    'frames never exceed MAX_FRAMES for a deep stack',
);
$assert(
    $deepThrew instanceof Threw && count($deepThrew->frames) === Threw::MAX_FRAMES,
    'a 200-deep stack fills exactly MAX_FRAMES (the cap engages)',
);

/**
 * 6) STRUCTURE-ONLY: every frame captured from a real `getTrace()` has EXACTLY the keys
 *    `{file, line, function}`. `getTrace()` entries also carry `args`, `class`, `type`, and
 *    `object`; none of them may reach a captured frame.
 */
$capturedKeySets = [];
foreach ([$local, $crossed, $deepThrew] as $captured) {
    if ($captured instanceof Threw) {
        foreach ($captured->frames as $frame) {
            $keys = array_keys($frame);
            sort($keys);
            $capturedKeySets[] = $keys;
        }
    }
}
$assert($capturedKeySets !== [], 'the structure-only check saw captured frames');
$assert(
    array_all($capturedKeySets, static fn (array $keys): bool => $keys === ['file', 'function', 'line']),
    'every captured frame key set is exactly {file, line, function} (no args, class, type, or object)',
);

/**
 * 5) BACK-COMPAT: a `Threw` built with no frames arg (the two existing positional sites' shape)
 *    has `frames === []` and every reader still works.
 */
$empty = new Threw('LogicException', 'no-frames');
$assert($empty->frames === [], 'a Threw built with no frames arg has frames === []');
$assert($empty->err() === 'LogicException: no-frames', 'the empty-frames Threw err() is intact');
$assert($empty->failed && $empty->threw && !$empty->ok, 'the empty-frames Threw predicates still work');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
