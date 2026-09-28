<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * CARRIED SCOPE — explicit, hierarchical dependency binding by context, non-Consumer.
 * A composition root derives a base scope that CARRIES a consumer-owned `GreetEnv`;
 * a child subtree derives its own scope carrying an overriding `GreetEnv` for itself
 * only (the base is untouched). Work is dispatched by binding the typed `Greeter`
 * from the scope's carried `GreetEnv` AT THE BOUNDARY and handing the unit what it
 * needs — the unit body only ever touches its own typed field, never the carrier.
 * No service locator, no ambient `get()`. Straight-line, no async/await.
 *
 * Run (from the ripht-php crate root):
 *   ./target/debug/run_php php/examples/capabilities.php
 *   composer -d php run example:capabilities
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

interface Greeter
{
    public function greet(string $name): string;
}

final class FormalGreeter implements Greeter
{
    public function greet(string $name): string
    {
        return "Good day, {$name}.";
    }
}

final class CasualGreeter implements Greeter
{
    public function greet(string $name): string
    {
        return "hey {$name}";
    }
}

/**
 * The consumer-owned environment carried on a scope: a typed shape this code owns
 * entirely. Core treats it as an opaque `mixed`; only this file knows it holds a
 * `Greeter`. `of()` binds it from a scope's carried value at the dispatch boundary,
 * failing loudly when no `Env` was established; `with()` derives an override.
 */
final readonly class GreetEnv
{
    public function __construct(
        public Greeter $greeter,
    ) {}

    public static function of(mixed $carried): self
    {
        return $carried instanceof self
            ? $carried
            : throw new \LogicException('no GreetEnv was carried on this scope');
    }

    public function with(Greeter $greeter): self
    {
        return new self($greeter);
    }
}

/**
 * A unit built from the far `GreetEnv` at dispatch. It closes over its own typed
 * `Greeter` and never reaches back into the carrier — the dependency is bound once,
 * at the boundary, by `fromEnv`.
 */
final readonly class GreetUnit
{
    public function __construct(
        private Greeter $greeter,
    ) {}

    public static function fromEnv(mixed $carried): self
    {
        return new self(GreetEnv::of($carried)->greeter);
    }

    public function greet(string $name): string
    {
        return $this->greeter->greet($name);
    }
}

/**
 * @return array{root: string, child: string, root_after: string, child_reaper: string}
 */
function capabilities_demo(): array
{
    $out = ['root' => '', 'child' => '', 'root_after' => '', 'child_reaper' => ''];

    new Runtime()->run(static function (Context $root) use (&$out): void {
        $baseEnv = new GreetEnv(new FormalGreeter());
        /** Composition root: derive the base scope carrying the default GreetEnv. */
        $base = $root->withCarried($baseEnv);
        /** A child subtree derives its own scope, carrying an overriding GreetEnv. */
        $child = $base->withCarried($baseEnv->with(new CasualGreeter()));

        /** onReap on a derived (carried) scope fires when that scope reaps — the hook
         *  receives the scope's raw Completion (Completed on a clean drain). */
        $child->onReap(function (Completion $completion) use (&$out): void {
            $out['child_reaper'] = $completion->ok ? 'reaped' : 'reaped-nonok';
        });

        /**
         * Dispatch binds the typed Greeter from the scope's carried GreetEnv at the
         * spawn boundary; each unit resolves it once and greets from its own field.
         * The two under `$base` see the FormalGreeter, the one under `$child` sees
         * the CasualGreeter override — proving the override is subtree-scoped. The
         * runtime drives every spawned fiber to completion before `run()` returns.
         */
        $base->spawn(static function (Context $ch) use (&$out): void {
            $out['root'] = GreetUnit::fromEnv($ch->carried())->greet('Grace');
        });
        $child->spawn(static function (Context $ch) use (&$out): void {
            $out['child'] = GreetUnit::fromEnv($ch->carried())->greet('Grace');
        });
        $base->spawn(static function (Context $ch) use (&$out): void {
            $out['root_after'] = GreetUnit::fromEnv($ch->carried())->greet('Grace');
        });
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(capabilities_demo(), JSON_PRETTY_PRINT), "\n";
}
