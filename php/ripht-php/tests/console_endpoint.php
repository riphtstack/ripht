<?php

declare(strict_types=1);

/**
 * The console's session handler, contributed as the `"console"` endpoint by the real
 * host (`bin/ripht`, `console` feature) and driven headless. The host runs with no
 * terminal on fd 0 or fd 1, so a valid config frame is answered with exactly ONE refusal frame and
 * then EOF:
 *
 *   1) the reply is JSON with `v === 1` and `refused === "terminal_unavailable"` — parsed,
 *      never byte-compared (key order is the console's), and `detail` is never matched;
 *   2) EOF follows that frame and no second frame arrives. The script waits for EOF before
 *      returning, so the handler's last write is never raced by process exit.
 *
 * The config body is the console's own fixture, sent verbatim; its schema is console-owned
 * and never restated here. Rendering is proven by the console's own tests, not here.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   RIPHT_CONSOLE_SESSION_CONFIG=tests/fixtures/session-config.json bin/ripht run tests/console_endpoint.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Runtime\Runtime;
use Ripht\Time;

const TIMEOUT_S = 5.0;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * Bounded cooperative wait: parks through `Time::sleep` until `$cond()` holds or the
 * timeout passes. `$cond` must read live state, so captured values are captured by
 * reference.
 */
$waitUntil = static function (callable $cond): bool {
    $deadline = microtime(true) + TIMEOUT_S;
    while (microtime(true) < $deadline) {
        if ($cond() === true) {
            return true;
        }
        Time::sleep(0.002);
    }

    return $cond() === true;
};

$case = 'console_refuses_terminal_unavailable_then_eof';
try {
    $configPath = getenv('RIPHT_CONSOLE_SESSION_CONFIG');
    if (!is_string($configPath) || $configPath === '') {
        throw new \RuntimeException('RIPHT_CONSOLE_SESSION_CONFIG is not set');
    }
    $config = file_get_contents($configPath);
    if ($config === false) {
        throw new \RuntimeException("cannot read the config fixture at {$configPath}");
    }

    /** @var list<string> $received */
    $received = [];
    $eof = false;
    $fault = null;
    new Runtime()->run(static function (Context $c) use (&$received, &$eof, &$fault, $config, $waitUntil): void {
        try {
            $duplex = Duplex::open($c, 'console', Policy::lossless());
        } catch (\Throwable $error) {
            /**
             * The runtime reports a throw as an outcome; keep it so a refused open names
             * its reason here instead of surfacing only as a missing frame.
             */
            $fault = $error;

            return;
        }
        $duplex->onEvent(static function (string $frame) use (&$received): void {
            $received[] = $frame;
        });
        /**
         * The loop fires the close hook from its teardown, which a far-side EOF reaches
         * without a local close().
         */
        $duplex->onClose(static function () use (&$eof): void {
            $eof = true;
        });
        $duplex->emit($config);

        $waitUntil(static function () use (&$eof): bool {
            return $eof;
        });
        $duplex->close();
    });

    if ($fault instanceof \Throwable) {
        throw $fault;
    }
    $assert($eof, "{$case}: the endpoint closed its end (EOF) within " . TIMEOUT_S . 's');
    $count = count($received);
    $assert($count === 1, "{$case}: exactly one frame arrived before EOF (got {$count})");

    if ($received !== []) {
        $reply = json_decode($received[0], true, 512, JSON_THROW_ON_ERROR);
        $assert(is_array($reply), "{$case}: the reply frame is a JSON object");
        $refused = is_array($reply) ? ($reply['refused'] ?? null) : null;
        $assert(is_array($reply) && ($reply['v'] ?? null) === 1, "{$case}: the reply carries v === 1");
        $assert(
            $refused === 'terminal_unavailable',
            "{$case}: the reply refuses terminal_unavailable (got " . get_debug_type($refused) . ' ' . var_export($refused, true) . ')',
        );
    }
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
