<?php

declare(strict_types=1);

/**
 * The operation fingerprint fails closed. With no secret installed in the host,
 * verify refuses `SecretUnavailable`, mint throws, and rehydrate refuses
 * `fingerprint_unavailable`. There is no default-secret fallback. The wire is the
 * shared fixture body fingerprint.php verifies; with no secret nothing can mint, so its `fp` is a well-formed
 * placeholder that verify never reaches.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   tests/bin/test-host tests/fingerprint_fail_closed.php --no-fp-secret
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Fixtures\FingerprintDoc;
use Ripht\Fixtures\FingerprintWire;
use Ripht\Native\Fingerprint;
use Ripht\Native\FingerprintCheck;
use Ripht\Native\ReactorFault;
use Ripht\Outcome\Refused;
use Ripht\Registry;
use Ripht\Wire;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$registry = new Registry();
$registry->declare(FingerprintDoc::class);

$wire = FingerprintWire::unminted();
$canonical = Wire::canonicalBody($wire);
$fp = new Fingerprint();

$assert(
    $fp->verify($canonical, $wire['fp']) === FingerprintCheck::SecretUnavailable,
    'fail-closed: verify refuses SecretUnavailable with no secret',
);

$mintThrew = false;
try {
    $fp->mint($canonical);
} catch (ReactorFault) {
    $mintThrew = true;
}
$assert($mintThrew, 'fail-closed: mint throws with no secret (never a default MAC)');

$rehydrated = $registry->rehydrate($wire);
$assert(
    $rehydrated instanceof Refused && $rehydrated->reason === 'fingerprint_unavailable',
    'fail-closed: rehydrate is Refused(fingerprint_unavailable) with no secret',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
