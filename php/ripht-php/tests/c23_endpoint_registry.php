<?php

declare(strict_types=1);

/**
 * C23 — the boot-frozen endpoint registry, seen from PHP. The `run_php` host contributes
 * one endpoint, `echo`, and freezes the set BEFORE its fork-child branch, so every unit
 * in every scope — and every `ripht_process_run` sibling — opens against the same set.
 *
 * Four independent cases, each reported under its own name:
 *   1) root_scope_opens_contributed_endpoint — the root scope opens `echo`, sends the
 *      config frame, receives `RDY`, closes, and the endpoint sees EOF.
 *   2) child_scope_opens_contributed_endpoint — the same from a spawned child scope
 *      (open-to-any-unit).
 *   3) fork_child_opens_contributed_endpoint — the same unit, run inside a
 *      `ripht_process_run` fork child, reports success through its Completion (the
 *      re-exec'd sibling boots with the parent's registry).
 *   4) unknown_endpoint_is_refused_as_a_value — `ripht_duplex_open` on an unregistered
 *      name returns the refusal value with reason `unknown_endpoint`; nothing throws.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c23_endpoint_registry -- --test-threads=1
 *   ./target/debug/run_php php/tests/c23_endpoint_registry.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Fixtures\EndpointComproot;
use Ripht\Fixtures\OpensEndpoint;
use Ripht\Outcome\Completed;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Refused;
use Ripht\Outcome\Threw;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$endpoint = 'echo';
$parentPid = getmypid() ?: 0;
$markers = [];

/** A fresh, not-yet-existing marker path the endpoint creates when it sees EOF. */
$markerPath = static function () use (&$markers): string {
    $path = sys_get_temp_dir() . '/' . uniqid('ripht_c23_', true) . '.marker';
    $markers[] = $path;

    return $path;
};

/** Describes an outcome or a returned value for a failure label. */
$describe = static fn (mixed $outcome): string => match (true) {
    $outcome instanceof Threw => "Threw {$outcome->class}: {$outcome->message}",
    $outcome instanceof HostFault => "HostFault: {$outcome->reason}",
    $outcome instanceof Refused => "Refused {$outcome->class}: {$outcome->reason}",
    $outcome instanceof \Throwable => $outcome::class . ": {$outcome->getMessage()}",
    default => get_debug_type($outcome),
};

/**
 * Asserts one handshake report from {@see OpensEndpoint}: `RDY` came back and the
 * endpoint saw the close.
 */
$assertHandshake = static function (string $case, mixed $report) use ($assert, $describe): void {
    $assert(is_array($report), "{$case}: the unit returned a handshake report (got {$describe($report)})");
    $assert(is_array($report) && ($report['ready'] ?? false) === true, "{$case}: the endpoint answered the config frame with RDY");
    $assert(is_array($report) && ($report['closed'] ?? false) === true, "{$case}: the endpoint saw EOF after close and wrote its cleanup marker");
};

/* ---- 1) root scope ---------------------------------------------------------------- */
$case = 'root_scope_opens_contributed_endpoint';
try {
    $unit = new OpensEndpoint($endpoint, $markerPath());
    $report = new Runtime()->run(static function (Context $c) use ($unit): mixed {
        try {
            return $unit($c);
        } catch (\Throwable $error) {
            return $error;
        }
    });
    $assertHandshake($case, $report);
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

/* ---- 2) spawned child scope ------------------------------------------------------- */
$case = 'child_scope_opens_contributed_endpoint';
try {
    $unit = new OpensEndpoint($endpoint, $markerPath());
    $outcome = new Runtime()->run(static fn (Context $c): mixed => $c->parallel([
        static fn (Context $child): array => $unit($child),
    ])[0]);
    $assert($outcome instanceof Completed, "{$case}: the child scope completed ({$describe($outcome)})");
    $assertHandshake($case, $outcome instanceof Completed ? $outcome->value : null);
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

/* ---- 3) ripht_process_run fork child ---------------------------------------------- */
$case = 'fork_child_opens_contributed_endpoint';
try {
    $unit = new OpensEndpoint($endpoint, $markerPath());
    $runtime = new Runtime(
        registry: new EndpointComproot()->registry(),
        comprootClass: EndpointComproot::class,
        autoloadPath: __DIR__ . '/../vendor/autoload.php',
    );
    $outcome = $runtime->run(static fn (Context $c): mixed => $c->runProcess($unit));
    $assert($outcome instanceof Completed, "{$case}: the fork child completed ({$describe($outcome)})");
    $report = $outcome instanceof Completed ? $outcome->value : null;
    $assertHandshake($case, $report);
    $pid = is_array($report) && is_int($report['pid'] ?? null) ? $report['pid'] : 0;
    $assert($pid !== $parentPid && $pid !== 0, "{$case}: the unit ran in a different process (pid {$pid})");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

/* ---- 4) unregistered name is a refusal value -------------------------------------- */
$case = 'unknown_endpoint_is_refused_as_a_value';
try {
    $refusal = ripht_duplex_open('probe-unregistered');
    $reason = $refusal['reason'] ?? '(none)';
    $assert(($refusal['ok'] ?? false) !== true, "{$case}: the open did not succeed");
    $assert(!array_key_exists('handle', $refusal), "{$case}: the refusal carries no handle");
    $assert(($refusal['kind'] ?? null) === 'refused', "{$case}: the value's kind is refused");
    $assert(is_int($refusal['protocol'] ?? null), "{$case}: the refusal carries its protocol version");
    $assert($reason === 'unknown_endpoint', "{$case}: the reason is unknown_endpoint (got {$reason})");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

foreach ($markers as $path) {
    if (file_exists($path)) {
        unlink($path);
    }
}

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
