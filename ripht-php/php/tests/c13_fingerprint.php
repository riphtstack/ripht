<?php

declare(strict_types=1);

/**
 * C13 — the operation fingerprint (P4 #7): a per-message MAC on a projected wire that
 * hardens the crossing against FORGE, TAMPER, and REPLAY-with-different-args, on top of
 * the Registry allowlist. Every hostile case must REFUSE at `Registry::rehydrate`
 * before a single object is constructed; an untampered wire rehydrates.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c13_fingerprint -- --test-threads=1
 *   ./target/debug/run_php php/tests/c13_fingerprint.php     # direct
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\HasCapabilities;
use Ripht\Contract\Projectable;
use Ripht\Fixtures\FileCapability;
use Ripht\Native\Fingerprint;
use Ripht\Native\FingerprintCheck;
use Ripht\Native\ReactorFault;
use Ripht\Outcome\Refused;
use Ripht\Registry;
use Ripht\Wire;

/** A plain Projectable with a string and an array arg — enough to tamper with. */
final readonly class Doc implements Projectable
{
    /** @param list<string> $tags */
    public function __construct(
        public string $title,
        public array $tags,
    ) {}
}

/** A Projectable that carries a required capability, so `caps` is non-empty to tamper with. */
final readonly class CappedDoc implements Projectable, HasCapabilities
{
    public function __construct(
        public string $title,
    ) {}

    /** @return list<FileCapability> */
    public function requiredCapabilities(): array
    {
        return [FileCapability::Read];
    }
}

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};
/** @param object $result */
$refusedWith = static fn (object $result, string $reason): bool =>
    $result instanceof Refused && $result->reason === $reason;

$registry = new Registry();
$registry->declare(Doc::class);
$registry->declare(CappedDoc::class, [FileCapability::Read]);

/** HAPPY PATH: an untampered projected wire verifies and rehydrates. */
$doc = new Doc('hello', ['a', 'b']);
$wire = Wire::project($doc);
$rebuilt = $registry->rehydrate($wire);
$assert(
    $rebuilt instanceof Doc && $rebuilt->title === 'hello' && $rebuilt->tags === ['a', 'b'],
    'happy path: an untampered projected wire rehydrates (fp verifies)',
);

/** FORGE (absent fp): a wire with no fingerprint never constructs. */
$noFp = $wire;
unset($noFp['fp']);
$assert($refusedWith($registry->rehydrate($noFp), 'fingerprint_invalid'), 'forge: an absent fp is Refused(fingerprint_invalid)');

/** FORGE (wrong fp): a bogus (well-formed hex) fingerprint never constructs. */
$wrongFp = $wire;
$wrongFp['fp'] = str_repeat('00', 32);
$assert($refusedWith($registry->rehydrate($wrongFp), 'fingerprint_invalid'), 'forge: a wrong fp is Refused(fingerprint_invalid)');

/** TAMPER (arg): mint a legit wire, then flip an arg before rehydrate → verify fails. */
$tamperedArg = $wire;
$tamperedArg['args']['title'] = 'HELLO-EDITED';
$assert($refusedWith($registry->rehydrate($tamperedArg), 'fingerprint_invalid'), 'tamper: a flipped arg is Refused(fingerprint_invalid)');

/**
 * TAMPER (caps): escalate a captured wire by appending a real extra token. The MAC
 * binds `caps`, so even a well-formed escalation token refuses at verify before the
 * far-side allowlist ever runs — proving the MAC, not just the Registry, closes it.
 */
$cappedWire = Wire::project(new CappedDoc('secret'));
$tamperedCaps = $cappedWire;
$tamperedCaps['caps'] = [
    Wire::capabilityToken(FileCapability::Read),
    Wire::capabilityToken(FileCapability::Write),
];
$assert($refusedWith($registry->rehydrate($tamperedCaps), 'fingerprint_invalid'), 'tamper: escalated caps are Refused(fingerprint_invalid)');

/**
 * REPLAY-WITH-DIFFERENT-ARGS — the threat that killed schema-only gating. Take a legit
 * wire's fp verbatim, swap its args for attacker-chosen values, resubmit. The MAC binds
 * fp to the args, so the recomputed canon no longer matches → Refused, never constructed.
 */
$replay = $wire;
$replay['args'] = ['title' => 'attacker-chosen', 'tags' => ['pwned']];
$assert($refusedWith($registry->rehydrate($replay), 'fingerprint_invalid'), 'replay-with-different-args: a captured fp with swapped args is Refused(fingerprint_invalid)');

/**
 * COLLISION / INJECTIVITY: two DISTINCT bodies must produce DISTINCT canonical bytes (a
 * collision would forge a wire). Guards the two ways a delimiter concat blurs but a
 * typed JSON document does not — a field-boundary shift, and a string-vs-int arg.
 */
$blurA = ['v' => 1, 'class' => 'Fo', 'args' => ['x' => 'oBar'], 'id' => 'i', 'caps' => []];
$blurB = ['v' => 1, 'class' => 'Foo', 'args' => ['x' => 'Bar'], 'id' => 'i', 'caps' => []];
$assert(Wire::canonicalBody($blurA) !== Wire::canonicalBody($blurB), 'collision: a field-boundary shift produces distinct canon bytes');
$typeA = ['v' => 1, 'class' => 'C', 'args' => ['x' => '1'], 'id' => 'i', 'caps' => []];
$typeB = ['v' => 1, 'class' => 'C', 'args' => ['x' => 1], 'id' => 'i', 'caps' => []];
$assert(Wire::canonicalBody($typeA) !== Wire::canonicalBody($typeB), 'collision: string "1" and int 1 produce distinct canon bytes');
$fp = new Fingerprint();
$assert(
    $fp->mint(Wire::canonicalBody($typeA)) !== $fp->mint(Wire::canonicalBody($typeB)),
    'collision: distinct bodies produce distinct fingerprints',
);

/** CANON KEY-ORDER: the canon is order-independent (recursive ksort), so a re-ordered body verifies. */
$reordered = ['caps' => $wire['caps'], 'fp' => $wire['fp'], 'id' => $wire['id'], 'args' => $wire['args'], 'class' => $wire['class'], 'v' => $wire['v']];
$assert($registry->rehydrate($reordered) instanceof Doc, 'canon is key-order-independent: a re-ordered wire still verifies');

/**
 * UNCANONICALIZABLE (json_encode failure): a NAN arg passes the scalar wire-safe check
 * but is unencodable. It must Refuse — never a silent empty canon that would collide
 * every unencodable body onto one MAC.
 */
$uncanon = ['v' => 1, 'class' => Doc::class, 'args' => ['title' => NAN, 'tags' => []], 'id' => 'i', 'caps' => [], 'fp' => str_repeat('00', 32)];
$assert($refusedWith($registry->rehydrate($uncanon), 'fingerprint_uncanonicalizable'), 'uncanonicalizable: a NAN arg is Refused(fingerprint_uncanonicalizable), not a passing empty-canon MAC');

/**
 * FAIL-CLOSED: with the secret env unset, mint throws and verify refuses
 * `secret_unavailable`, so rehydrate refuses `fingerprint_unavailable`. There is no
 * default-secret fallback. The env is restored so nothing after this sees the unset.
 */
$savedSecret = getenv('RIPHT_FP_SECRET');
putenv('RIPHT_FP_SECRET');
$canonForClosed = Wire::canonicalBody($wire);
$assert(
    $fp->verify($canonForClosed, $wire['fp']) === FingerprintCheck::SecretUnavailable,
    'fail-closed: verify refuses SecretUnavailable with no secret',
);
$mintThrew = false;
try {
    $fp->mint($canonForClosed);
} catch (ReactorFault) {
    $mintThrew = true;
}
$assert($mintThrew, 'fail-closed: mint throws with no secret (never a default MAC)');
$assert($refusedWith($registry->rehydrate($wire), 'fingerprint_unavailable'), 'fail-closed: rehydrate is Refused(fingerprint_unavailable) with no secret');
if ($savedSecret !== false) {
    putenv('RIPHT_FP_SECRET=' . $savedSecret);
}
/** With the secret restored, the happy wire verifies again — proving the unset was the only cause. */
$assert(
    $savedSecret !== false && $registry->rehydrate($wire) instanceof Doc,
    'fail-closed: restoring the secret makes the same wire verify again',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
