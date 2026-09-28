<?php

declare(strict_types=1);

/**
 * C4 — carried-scope binding: a scope carries one opaque, consumer-typed value,
 * resolved nearest-ancestor-first; a child subtree derives its own carried value
 * that shadows the parent for that subtree only, and the derivation is observable
 * through the tree's `onScopeDerived` hook. Dependencies are bound from the carried
 * value AT DISPATCH through a consumer factory — the unit body only touches its own
 * typed field. The terse-unit enabler, at the mechanism level — no framework, no
 * ambient locator.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c4_capabilities -- --test-threads=1
 *   ./target/debug/run_php php/tests/c4_capabilities.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completed;
use Ripht\Contract\Context;
use Ripht\Contract\Threw;
use Ripht\Runtime\Runtime;

interface Clock
{
    public function label(): string;
}

final class RootClock implements Clock
{
    public function label(): string
    {
        return 'root';
    }
}

final class ChildClock implements Clock
{
    public function label(): string
    {
        return 'child';
    }
}

/** The consumer's own fault when a scope carries no Env — NOT the engine's concern. */
final class NoEnv extends \RuntimeException
{
    public static function unestablished(): self
    {
        return new self('no Env was carried on this scope');
    }
}

/**
 * The consumer-owned environment carried on a scope: opaque `mixed` to core, typed
 * here. `of()` binds it from a scope's carried value at the dispatch boundary and
 * raises the consumer's own error when nothing was established; `with()` derives an
 * override.
 */
final readonly class Env
{
    public function __construct(
        public Clock $clock,
    ) {}

    public static function of(mixed $carried): self
    {
        return $carried instanceof self
            ? $carried
            : throw NoEnv::unestablished();
    }

    public function with(Clock $clock): self
    {
        return new self($clock);
    }
}

/** A unit built from the carried Env at dispatch; its body only reads its own field. */
final readonly class ClockUnit
{
    public function __construct(
        private Clock $clock,
    ) {}

    public static function fromEnv(mixed $carried): self
    {
        return new self(Env::of($carried)->clock);
    }

    public function label(): string
    {
        return $this->clock->label();
    }
}

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * Subscribe to scope derivations by handing the Runtime an `onScopeDerived` hook.
 * It records the carried label the child establishes and the parent label it
 * shadows, so the override is provable from the outside — no locator to mock.
 *
 * @var list<array{derived: ?string, shadowed: ?string}> $derivations
 */
$derivations = [];
$runtime = new Runtime(
    onScopeDerived: static function (Context $parent, Context $child) use (&$derivations): void {
        $childEnv = $child->carried();
        $parentEnv = $parent->carried();
        $derivations[] = [
            'derived' => $childEnv instanceof Env ? $childEnv->clock->label() : null,
            'shadowed' => $parentEnv instanceof Env ? $parentEnv->clock->label() : null,
        ];
    },
);

/** Resolve a unit under a scope, returning its raw Completion. */
$resolve = static fn (Context $scope): mixed => $scope->parallel([
    static fn (Context $ch): string => ClockUnit::fromEnv($ch->carried())->label(),
])[0];

$out = $runtime->run(static function (Context $root) use ($resolve): array {
    $baseEnv = new Env(new RootClock());
    /** Composition root: derive the base scope carrying the default Env. */
    $base = $root->withCarried($baseEnv);
    /** A child subtree derives its own scope carrying an overriding Env. */
    $child = $base->withCarried($baseEnv->with(new ChildClock()));

    return [
        'atBase' => $resolve($base),
        'atChild' => $resolve($child),
        /** A scope with no Env established: the factory raises the consumer error. */
        'noEnv' => $resolve($root),
    ];
});

$atBase = $out['atBase'];
$atChild = $out['atChild'];
$noEnv = $out['noEnv'];

$assert($atBase instanceof Completed && $atBase->value === 'root', 'a unit under the base scope resolves the base Env (nearest-ancestor)');
$assert($atChild instanceof Completed && $atChild->value === 'child', 'a child override wins for a unit inside the child subtree');
$assert($atBase instanceof Completed && $atBase->value === 'root', 'the override is subtree-scoped — the base is unaffected');
$assert(
    $noEnv instanceof Threw && $noEnv->class === 'NoEnv',
    'a unit whose Env was never established surfaces the consumer error as Threw (not an engine capability fault)',
);

$assert(count($derivations) === 2, 'the onScopeDerived hook observed both derivations');
$assert(
    ($derivations[1]['derived'] ?? null) === 'child' && ($derivations[1]['shadowed'] ?? null) === 'root',
    'the child derivation carried "child", shadowing the base "root"',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
