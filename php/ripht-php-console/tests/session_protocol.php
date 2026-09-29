<?php

declare(strict_types=1);

/**
 * SESSION PROTOCOL — inbound frame classification and the session's output hold, both pure.
 *
 * Handler-shaped bodies classify into ReadyFrame, RefusedFrame, and EventFrame in arrival order; a
 * malformed body becomes a counted BadFrame and receive() never throws, because it runs inside the
 * duplex handler where a throw tears the session down. The output hold keeps script output up to its
 * capacity, counts and flags what it drops, and always hands the output buffer ''. No natives, no
 * terminal.
 *
 * Run: ~/.ripht/php/bin/php php/tests/session_protocol.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Session\BadFrame;
use Ripht\Console\Session\EventFrame;
use Ripht\Console\Session\OutputHold;
use Ripht\Console\Session\ReadyFrame;
use Ripht\Console\Session\RefusalCode;
use Ripht\Console\Session\RefusedFrame;
use Ripht\Console\Session\SessionProtocol;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Console\Terminal\ResizeEvent;

/** @var list<string> $failures */
$failures = [];
$check = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$ready = new SessionProtocol()->receive('{"v":1,"ready":true}');
$check($ready instanceof ReadyFrame, 'P3-T1: a ready body classifies as ReadyFrame');

$refused = new SessionProtocol()->receive('{"v":1,"refused":"terminal_unavailable","detail":"x"}');
$check(
    $refused instanceof RefusedFrame && $refused->refusal->code === RefusalCode::TerminalUnavailable,
    'P3-T2: a refusal body classifies as RefusedFrame carrying terminal_unavailable',
);

$protocol = new SessionProtocol();
$malformed = [
    'a body that is not JSON' => 'not json',
    'a wrong v' => '{"v":2,"ready":true}',
    'an unknown field' => '{"v":1,"ready":true,"extra":1}',
];
foreach ($malformed as $label => $body) {
    try {
        $inbound = $protocol->receive($body);
        $check($inbound instanceof BadFrame, "P3-T3: {$label} classifies as BadFrame");
    } catch (\Throwable) {
        $check(false, "P3-T3: receive() does not throw on {$label}");
    }
}
$check($protocol->badFrames() === 3, 'P3-T3: three malformed bodies count three bad frames');

$protocol = new SessionProtocol();
$sequence = array_map($protocol->receive(...), [
    '{"v":1,"event":{"kind":"key","code":null,"char":"a","ctrl":false,"alt":false,"shift":false,"meta":false}}',
    '{"v":1,"event":{"kind":"resize","columns":80,"rows":24}}',
]);
$check(
    $sequence[0] instanceof EventFrame && $sequence[0]->event instanceof KeyEvent
        && $sequence[0]->event->char === 'a',
    'P3-T4: the key body classifies first, as an EventFrame carrying a KeyEvent',
);
$check(
    $sequence[1] instanceof EventFrame && $sequence[1]->event instanceof ResizeEvent
        && $sequence[1]->event->columns === 80 && $sequence[1]->event->rows === 24,
    'P3-T4: the resize body classifies second, as an EventFrame carrying a ResizeEvent',
);
$check($protocol->badFrames() === 0, 'P3-T4: well-formed events count no bad frames');

$hold = new OutputHold(10);
$returned = [$hold->hold('12345'), $hold->hold('67890')];
$check($hold->held() === '1234567890', 'P3-T12: output up to the capacity is held whole');
$check(!$hold->overflowed() && $hold->dropped() === 0, 'P3-T12: filling exactly to capacity is not an overflow');
$returned[] = $hold->hold('abc');
$check($hold->held() === '1234567890', 'P3-T12: output past the capacity is not held');
$check($hold->dropped() === 3 && $hold->overflowed(), 'P3-T12: output past the capacity is counted and flagged');
$check($returned === ['', '', ''], 'P3-T12: hold() always returns an empty string');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
