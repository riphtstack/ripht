<?php

declare(strict_types=1);

/**
 * The surface Contract loads and its value types construct.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/contract.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\Completed;
use Ripht\Outcome\CompletionStatus;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Refused;
use Ripht\Outcome\Threw;

$interfaces = ['Context', 'Completion', 'Projectable', 'Runnable', 'IdentityKeyed', 'HasCapabilities', 'Channel', 'Transport', 'Runtime'];
$outcomeClasses = ['Completed', 'Cancelled', 'Threw', 'HostFault', 'Refused'];
$channelClasses = ['ChannelClosed', 'SelectResult'];

$failures = [];
foreach ($interfaces as $i) {
    if (!interface_exists("Ripht\\Contract\\{$i}")) {
        $failures[] = "missing interface {$i}";
    }
}
foreach ($outcomeClasses as $c) {
    if (!class_exists("Ripht\\Outcome\\{$c}")) {
        $failures[] = "missing class {$c}";
    }
}
foreach ($channelClasses as $c) {
    if (!class_exists("Ripht\\Channel\\{$c}")) {
        $failures[] = "missing class {$c}";
    }
}
if (!enum_exists(CancelCause::class)) {
    $failures[] = 'missing enum CancelCause';
}
if (!enum_exists(CompletionStatus::class)) {
    $failures[] = 'missing enum CompletionStatus';
}
if (!trait_exists('Ripht\\Outcome\\CompletionMarks')) {
    $failures[] = 'missing trait CompletionMarks';
}
if (!method_exists(Ripht\Contract\Context::class, 'effectiveCancelCause')) {
    $failures[] = 'Context::effectiveCancelCause';
}
if (!class_exists(Ripht\Duplex\EmitOnClosed::class)) {
    $failures[] = 'missing class Duplex\\EmitOnClosed';
}

/** The value variants construct and expose their marks. */
$completed = new Completed('payload', 'id-1', 10, 20);
$cancelled = new Cancelled(CancelCause::SiblingFault, 'branch 3 faulted', 'id-2', 5, 6);
$threw = new Threw('RuntimeException', 'boom', ['contract_violation' => false, 'crossed_process' => true], 'id-3');
$hostFault = new HostFault('fd_exhaustion');
$refused = new Refused('App\\Nope', 'not_declared');

if ($completed->value !== 'payload' || $completed->identity !== 'id-1' || $completed->endedNs !== 20) {
    $failures[] = 'Completed shape';
}
if ($cancelled->cause !== CancelCause::SiblingFault) {
    $failures[] = 'Cancelled cause';
}
if ($threw->class !== 'RuntimeException' || ($threw->provenance['crossed_process'] ?? null) !== true) {
    $failures[] = 'Threw provenance';
}
if ($hostFault->reason !== 'fd_exhaustion' || $refused->reason !== 'not_declared') {
    $failures[] = 'HostFault/Refused shape';
}

/** The property-based introspection surface: status + predicates + duration, no instanceof ladder. */
if (
    $completed->status !== CompletionStatus::Completed
    || !$completed->ok || $completed->failed || $completed->cancelled || $completed->threw || $completed->hostFaulted
    || $completed->durationNs !== 10
) {
    $failures[] = 'Completed introspection';
}
if ($cancelled->status !== CompletionStatus::Cancelled || !$cancelled->cancelled || $cancelled->ok || $cancelled->failed) {
    $failures[] = 'Cancelled introspection';
}
if ($threw->status !== CompletionStatus::Threw || !$threw->threw || !$threw->failed || $threw->ok) {
    $failures[] = 'Threw introspection';
}
if ($hostFault->status !== CompletionStatus::HostFault || !$hostFault->hostFaulted || !$hostFault->failed || $hostFault->ok) {
    $failures[] = 'HostFault introspection';
}

/** The value extraction methods: value() on success, valueOr()/throw off it. */
$threwOnNonCompleted = false;
try {
    $cancelled->value();
} catch (\LogicException) {
    $threwOnNonCompleted = true;
}
if ($completed->value() !== 'payload' || $completed->valueOr('x') !== 'payload' || $cancelled->valueOr('fallback') !== 'fallback' || !$threwOnNonCompleted) {
    $failures[] = 'value extraction';
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
