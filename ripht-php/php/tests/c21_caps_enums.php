<?php

declare(strict_types=1);

/**
 * C21 — capabilities as typed enums (#6). The PHP API carries `list<Capability>`
 * (a Capability is a CASE of an enum implementing `Ripht\Contract\Capability`), while
 * the WIRE stays `list<string>` tokens so the operation-fingerprint MAC body is UNMOVED.
 *
 * The security line under test: the far-side cap gate compares wire tokens as OPAQUE
 * STRINGS against the trusted GRANTED set and never instantiates a Capability from a
 * wire token. An unknown/forged token — even under a VALID MAC — fails the gate
 * (fail-closed) rather than materializing a class the wire named. Token minting and
 * checking share ONE serialization (`Wire::capabilityToken`, from `->name`), so the two
 * sides are byte-identical. c13 covers tamper/forge/replay of the MAC over these tokens.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c21_caps_enums -- --test-threads=1
 *   ./target/debug/run_php php/tests/c21_caps_enums.php     # direct
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Capability;
use Ripht\Contract\HasCapabilities;
use Ripht\Contract\Projectable;
use Ripht\Fixtures\FileCapability;
use Ripht\Fixtures\NetCapability;
use Ripht\Native\Fingerprint;
use Ripht\Outcome\Refused;
use Ripht\Registry;
use Ripht\Wire;

/** Requires one capability from the pure (non-backed) enum. */
final readonly class FileDoc implements Projectable, HasCapabilities
{
    public function __construct(
        public string $title,
    ) {}

    /** @return list<Capability> */
    public function requiredCapabilities(): array
    {
        return [FileCapability::Read];
    }
}

/** Requires one capability from the BACKED enum (case name `Read`, value `net.read`). */
final readonly class NetDoc implements Projectable, HasCapabilities
{
    public function __construct(
        public string $title,
    ) {}

    /** @return list<Capability> */
    public function requiredCapabilities(): array
    {
        return [NetCapability::Read];
    }
}

/** Requires several caps across BOTH enums, returned deliberately UNSORTED. */
final readonly class MultiDoc implements Projectable, HasCapabilities
{
    public function __construct(
        public string $title,
    ) {}

    /** @return list<Capability> */
    public function requiredCapabilities(): array
    {
        return [NetCapability::Connect, FileCapability::Write, FileCapability::Read];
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

/**
 * 1) TYPED declare + required: a Projectable requiring `[FileCapability::Read]`, declared
 *    with a granted SUPERSET (`Read` + `Write`), rehydrates to the real object.
 */
$fileWire = Wire::project(new FileDoc('report'));
$supersetRegistry = new Registry();
$supersetRegistry->declare(FileDoc::class, [FileCapability::Read, FileCapability::Write]);
$rebuilt = $supersetRegistry->rehydrate($fileWire);
$assert(
    $rebuilt instanceof FileDoc && $rebuilt->title === 'report',
    'typed declare+required: a granted superset rehydrates the real object',
);

/** The rebuilt object carries NO caps state — the gate discards them (the line to defend). */
$assert(
    $rebuilt instanceof FileDoc && !property_exists($rebuilt, 'caps'),
    'caps are gated and discarded — never stored on the rehydrated object',
);

/**
 * 2) WIRE TOKEN SHAPE: the wire `caps` are `FQCN::CaseName` strings. For the BACKED enum
 *    the token is the case NAME (`::Read`), NOT the backing value (`net.read`).
 */
$assert(
    $fileWire['caps'] === [FileCapability::class . '::Read'],
    'wire token shape: a pure-enum cap mints to FQCN::CaseName',
);
$netWire = Wire::project(new NetDoc('call'));
$assert(
    $netWire['caps'] === [NetCapability::class . '::Read'],
    'wire token shape: a BACKED-enum cap mints from ->name, not ->value',
);
$assert(
    !str_contains($netWire['caps'][0], 'net.read'),
    'wire token shape: the backing value never leaks into the token',
);

/**
 * SORT DETERMINISM: MultiDoc returns its caps unsorted; the wire caps come out sorted by
 * token string, so the MAC body is a stable function of the capability SET, not of
 * declaration order.
 */
$multiWire = Wire::project(new MultiDoc('batch'));
$expectedSorted = [
    FileCapability::class . '::Read',
    FileCapability::class . '::Write',
    NetCapability::class . '::Connect',
];
$assert(
    $multiWire['caps'] === $expectedSorted,
    'sort determinism: wire caps are sorted by token string regardless of required order',
);

/**
 * 3) MISSING cap → ungranted: FileDoc requires `Read`, but only `Write` is granted. The
 *    wire's MAC verifies (it is a legit projection); the cap gate then refuses.
 */
$wrongGrantRegistry = new Registry();
$wrongGrantRegistry->declare(FileDoc::class, [FileCapability::Write]);
$assert(
    $refusedWith($wrongGrantRegistry->rehydrate($fileWire), 'ungranted'),
    'missing cap: a required cap absent from the granted set is Refused(ungranted)',
);

/**
 * 4) FAIL-CLOSED on a forged token under a VALID MAC. Take a legit FileDoc wire, replace
 *    its caps with a forged token naming a case that exists in NO enum
 *    (`FileCapability::Admin` — there is no `Admin` case), then RE-MINT the fingerprint
 *    over the tampered body so the MAC is VALID. Grant the real cap (`Read`). The forged
 *    token is compared as an opaque string, misses the granted set, and refuses
 *    `ungranted` — proving the REFUSAL is the caps gate, not the MAC.
 *
 *    This is also the no-instantiation proof: if the decode path did `constant($token)`,
 *    `ReflectionEnum`, or `Enum::from()` on the wire string, `FileCapability::Admin` would
 *    raise an uncaught `Error` (it is before the construct try/catch) and fatal this
 *    script. A clean `Refused('ungranted')` is the evidence that the token stayed opaque.
 */
$forged = $fileWire;
$forged['caps'] = [FileCapability::class . '::Admin'];
unset($forged['fp']);
$forged['fp'] = new Fingerprint()->mint(Wire::canonicalBody($forged));
$forgedRegistry = new Registry();
$forgedRegistry->declare(FileDoc::class, [FileCapability::Read]);
$assert(
    $refusedWith($forgedRegistry->rehydrate($forged), 'ungranted'),
    'fail-closed: a forged token under a VALID re-minted MAC is Refused(ungranted), not instantiated',
);

/**
 * 5) CROSS-ENUM COLLISION SAFETY: `FileCapability::Read` and `NetCapability::Read` share a
 *    case NAME but produce DISTINCT tokens (FQCN prefix). A grant of one never satisfies a
 *    requirement of the other.
 */
$assert(
    Wire::capabilityToken(FileCapability::Read) !== Wire::capabilityToken(NetCapability::Read),
    'cross-enum collision: same case name in two enums produces distinct tokens',
);
$netRequiredFileGranted = new Registry();
$netRequiredFileGranted->declare(NetDoc::class, [FileCapability::Read]);
$assert(
    $refusedWith($netRequiredFileGranted->rehydrate($netWire), 'ungranted'),
    'cross-enum collision: granting File::Read does not satisfy a Net::Read requirement',
);
$netRequiredNetGranted = new Registry();
$netRequiredNetGranted->declare(NetDoc::class, [NetCapability::Read]);
$assert(
    $netRequiredNetGranted->rehydrate($netWire) instanceof NetDoc,
    'cross-enum collision: granting the matching Net::Read rehydrates',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
