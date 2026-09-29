<?php

declare(strict_types=1);

/**
 * C25 (R2, I-3) — every `ripht_*` native registers with the argument shape CONTRACT.md
 * states. ReflectionFunction reads the registered arginfo exactly as Zend does, so this
 * catches a wrong row-0 required count or a parameter-name slip no Rust-side accessor can
 * see. The table below is a LITERAL transcription of CONTRACT.md — the second, independent
 * statement of the contract — never derived from the Rust registration.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c25_native_registration -- --test-threads=1
 *   ../target/debug/run_php php/tests/c25_native_registration.php
 */

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * name => [required parameter count, [parameter name => optional?, in order]].
 * A trailing `?int timeout_ns` is optional (`= null`, "null = forever"); every other
 * parameter is required.
 *
 * @var array<string, array{int, array<string, bool>}> $contract
 */
$contract = [
    'ripht_reactor_wait' => [1, ['waiter' => false, 'timeout_ns' => true]],
    'ripht_fd_open' => [0, []],
    'ripht_fd_socketpair' => [0, []],
    'ripht_fd_arm' => [3, ['handle' => false, 'readable' => false, 'writable' => false]],
    'ripht_fd_disarm' => [1, ['handle' => false]],
    'ripht_fd_poll' => [0, ['timeout_ns' => true]],
    'ripht_fd_read' => [2, ['handle' => false, 'max' => false]],
    'ripht_fd_write' => [2, ['handle' => false, 'data' => false]],
    'ripht_fd_close' => [1, ['handle' => false]],
    'ripht_std_stream' => [1, ['which' => false]],
    'ripht_offload_thread' => [1, ['work_units' => false]],
    'ripht_net_connect' => [3, ['host' => false, 'port' => false, 'tls' => false]],
    'ripht_net_connect_result' => [1, ['handle' => false]],
    'ripht_reactor_watch' => [2, ['waiter' => false, 'pid' => false]],
    'ripht_reactor_unwatch' => [2, ['waiter' => false, 'token' => false]],
    'ripht_reactor_notify' => [1, ['sender' => false]],
    'ripht_reactor_consume_work' => [2, ['waiter' => false, 'token' => false]],
    'ripht_reactor_close' => [1, ['handle' => false]],
    'ripht_process_run' => [0, []],
    'ripht_duplex_open' => [1, ['endpoint' => false]],
    'ripht_fingerprint_mint' => [1, ['canonical_body' => false]],
    'ripht_fingerprint_verify' => [2, ['canonical_body' => false, 'fp' => false]],
];

$assert(count($contract) === 22, 'the contract table lists all 22 natives');

foreach ($contract as $name => [$required, $params]) {
    if (!function_exists($name)) {
        $failures[] = "{$name}: not registered";

        continue;
    }

    $reflection = new ReflectionFunction($name);
    $parameters = $reflection->getParameters();
    $names = array_keys($params);
    $actualCount = $reflection->getNumberOfParameters();
    $actualRequired = $reflection->getNumberOfRequiredParameters();
    $actualNames = array_map(
        static fn (ReflectionParameter $parameter): string => $parameter->getName(),
        $parameters,
    );

    $assert($actualCount === count($params), "{$name}: parameter count " . count($params) . ", got {$actualCount}");
    $assert($actualRequired === $required, "{$name}: required count {$required}, got {$actualRequired}");
    $assert(
        $actualNames === $names,
        "{$name}: parameter names [" . implode(', ', $names) . '], got [' . implode(', ', $actualNames) . ']',
    );

    foreach ($parameters as $position => $parameter) {
        $expected = $params[$parameter->getName()] ?? null;
        if ($expected === null) {
            continue;
        }

        $label = $expected ? 'optional' : 'required';
        $actual = $parameter->isOptional() ? 'optional' : 'required';
        $assert($actual === $label, "{$name}: parameter " . ($position + 1) . " \${$parameter->getName()} is {$label}, got {$actual}");
    }
}

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
