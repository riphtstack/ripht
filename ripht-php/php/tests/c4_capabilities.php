<?php

declare(strict_types=1);

/**
 * C4 — hierarchical capability-carry: subtree-scoped provide/get (child inherits +
 * overrides; get resolves up the chain) + bindVerb root-PFA (a verb arrives
 * pre-wired, zero get() in userland). The terse-verb enabler, at the mechanism
 * level — no framework.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c4_capabilities -- --test-threads=1
 *   ./target/debug/run_php php/tests/c4_capabilities.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\CapabilityMissing;
use Ripht\Contract\Context;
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

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** A helper that resolves the capability from whatever context it is handed — proving up-chain resolution. */
$labelFrom = static fn (Context $c): string => $c->need(Clock::class)->label();

$out = new Runtime()->run(static function (Context $root) use ($labelFrom): array {
    $root->provide(new RootClock());
    $child = $root->child();

    /** 1) up-chain: the child inherits the root's capability before providing its own. */
    $inherited = $labelFrom($child);

    /** 2) override: the child provides its own for its subtree; the root is untouched. */
    $child->provide(new ChildClock());
    $atChild = $labelFrom($child);
    $atRoot = $labelFrom($root);

    /** 3) has()/need(): a probe is false and need() throws for a capability never provided. */
    $hasMissing = $root->has(\stdClass::class);
    $threwMissing = false;
    try {
        $root->need(\stdClass::class);
    } catch (CapabilityMissing) {
        $threwMissing = true;
    }

    /**
     * 4) bindVerb root-PFA: the verb arrives with Clock pre-resolved from the context
     *    it was bound to — the caller passes only the real argument, zero get().
     */
    $verb = static fn (Clock $clock, string $suffix): string => $clock->label() . $suffix;
    $boundAtRoot = $root->bindVerb($verb, [Clock::class])('!');
    $boundAtChild = $child->bindVerb($verb, [Clock::class])('!');

    return [
        'inherited' => $inherited,
        'atChild' => $atChild,
        'atRoot' => $atRoot,
        'hasMissing' => $hasMissing,
        'threwMissing' => $threwMissing,
        'boundAtRoot' => $boundAtRoot,
        'boundAtChild' => $boundAtChild,
    ];
});

$assert($out['inherited'] === 'root', 'a child inherits the root capability (up-chain resolution)');
$assert($out['atChild'] === 'child', 'a child override wins inside the child subtree');
$assert($out['atRoot'] === 'root', 'the override is subtree-scoped — the root is unaffected');
$assert($out['hasMissing'] === false, 'has() is false for a capability never provided');
$assert($out['threwMissing'] === true, 'need() throws CapabilityMissing for an absent capability');
$assert($out['boundAtRoot'] === 'root!', 'bindVerb pre-resolves from the root context (zero get())');
$assert($out['boundAtChild'] === 'child!', 'bindVerb respects the context it was bound to (child override)');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
