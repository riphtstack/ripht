<?php

declare(strict_types=1);

/**
 * C5 — the Wire/Registry projection carrier. Any Projectable projects to an inert
 * versioned value, crosses a REAL process boundary (pcntl fork + socket pair), and
 * rehydrates-or-refuses on the far side; identity survives. Gating (undeclared /
 * ungranted / version-skew) is refusal-as-value, never a throw.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c5_carrier -- --test-threads=1
 *   ./target/debug/run_php php/tests/c5_carrier.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\HasCapabilities;
use Ripht\Contract\IdentityKeyed;
use Ripht\Contract\Projectable;
use Ripht\Fixtures\FileCapability;
use Ripht\Native\Fingerprint;
use Ripht\Outcome\Refused;
use Ripht\Registry;
use Ripht\Wire;

/** A plain Projectable — identity is derived from its ctor args. */
final readonly class Point implements Projectable
{
    public function __construct(
        public int $x,
        public int $y,
    ) {}
}

/** A Projectable that needs a capability granted on the far side. */
final readonly class Secret implements Projectable, HasCapabilities
{
    public function __construct(
        public string $value,
    ) {}

    /** @return list<FileCapability> */
    public function requiredCapabilities(): array
    {
        return [FileCapability::Read];
    }
}

/** A Projectable that (wrongly) holds a nested object — not wire-safe. */
final readonly class Nested implements Projectable
{
    public function __construct(
        public Point $inner,
    ) {}
}

/** A Projectable that supplies its own identity. */
final readonly class Named implements Projectable, IdentityKeyed
{
    public function __construct(
        public string $name,
    ) {}

    public function identityKey(): string
    {
        return 'named:' . $this->name;
    }
}

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** 1) In-process round-trip: a declared Projectable rehydrates by name; identity + args survive. */
$point = new Point(3, 4);
$wire = Wire::project($point);
$registry = new Registry();
$registry->declare(Point::class);
$rebuilt = $registry->rehydrate($wire);
$assert($rebuilt instanceof Point && $rebuilt->x === 3 && $rebuilt->y === 4, 'a declared Projectable rehydrates by name');
$assert($rebuilt instanceof Point && Wire::project($rebuilt)['id'] === $wire['id'], 'derived identity survives a round-trip');

/** 2) Undeclared class → Refused, never instantiated. */
$undeclaredRegistry = new Registry();
$undeclared = $undeclaredRegistry->rehydrate($wire);
$assert($undeclared instanceof Refused && $undeclared->reason === 'undeclared', 'an undeclared class is Refused(undeclared)');

/** 3) Ungranted capability → Refused; grant it → rehydrates. */
$secretWire = Wire::project(new Secret('s3cr3t'));
$ungrantedRegistry = new Registry();
/** Declared, but 'db' not granted. */
$ungrantedRegistry->declare(Secret::class);
$ungranted = $ungrantedRegistry->rehydrate($secretWire);
$assert($ungranted instanceof Refused && $ungranted->reason === 'ungranted', 'an ungranted capability is Refused(ungranted)');
$grantedRegistry = new Registry();
$grantedRegistry->declare(Secret::class, [FileCapability::Read]);
$granted = $grantedRegistry->rehydrate($secretWire);
$assert($granted instanceof Secret && $granted->value === 's3cr3t', 'granting the capability lets it rehydrate');

/**
 * 4) Version skew → Refused. The fingerprint is verified BEFORE the version gate, so a
 *    version-skewed wire must still carry a VALID fp for its own (skewed) body to reach
 *    the version check — re-mint over the v=999 body. (A skewed body with a stale fp is
 *    tampering and refuses as `fingerprint_invalid`, covered by c13.)
 */
$skewed = $wire;
$skewed['v'] = 999;
unset($skewed['fp']);
$skewed['fp'] = new Fingerprint()->mint(Wire::canonicalBody($skewed));
$skew = $registry->rehydrate($skewed);
$assert($skew instanceof Refused && $skew->reason === 'version_skew', 'a version skew is Refused(version_skew)');

/** 5) IdentityKeyed supplies its own key. */
$assert(Wire::project(new Named('alpha'))['id'] === 'named:alpha', 'IdentityKeyed supplies its own identity');

/** 5b) A non-wire-safe ctor arg (a nested object) throws at project-time, deliberately. */
$notWireSafe = false;
try {
    Wire::project(new Nested(new Point(1, 2)));
} catch (\InvalidArgumentException) {
    $notWireSafe = true;
}
$assert($notWireSafe, 'a non-wire-safe ctor arg throws at project-time (not a silent dead ref)');

/**
 * 6) REAL process boundary: parent projects, a forked child rehydrates and returns
 *    the rebuilt identity + a computed value; identity survives the crossing.
 */
[$parentSock, $childSock] = stream_socket_pair(STREAM_PF_UNIX, STREAM_SOCK_STREAM, STREAM_IPPROTO_IP);
$crossed = new Point(11, 31);
$crossedWire = Wire::project($crossed);
$pid = pcntl_fork();
if ($pid === 0) {
    fclose($parentSock);
    $incoming = stream_get_contents($childSock);
    /** @var array{v?: int, class?: string, args?: array<string, mixed>, id?: string, caps?: list<string>} $decoded */
    $decoded = json_decode($incoming, true);
    $childRegistry = new Registry();
    $childRegistry->declare(Point::class);
    $result = $childRegistry->rehydrate($decoded);
    $reply = $result instanceof Point
        ? json_encode(['id' => Wire::project($result)['id'], 'sum' => $result->x + $result->y], JSON_THROW_ON_ERROR)
        : json_encode(['refused' => true], JSON_THROW_ON_ERROR);
    fwrite($childSock, $reply);
    fclose($childSock);
    exit(0);
}
fclose($childSock);
fwrite($parentSock, json_encode($crossedWire, JSON_THROW_ON_ERROR));
stream_socket_shutdown($parentSock, STREAM_SHUT_WR);
$reply = stream_get_contents($parentSock);
fclose($parentSock);
pcntl_waitpid($pid, $status);
/** @var array{id?: string, sum?: int, refused?: bool} $childResult */
$childResult = json_decode($reply, true);
$assert(($childResult['id'] ?? null) === $crossedWire['id'], 'identity survived a real process boundary');
$assert(($childResult['sum'] ?? null) === 42, 'the far-side rehydrated object computed on real state (11+31)');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
