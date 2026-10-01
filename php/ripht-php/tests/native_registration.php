<?php

declare(strict_types=1);

/**
 * Every `ripht_*` native registers with the argument shape CONTRACT.md states.
 * ReflectionFunction reads the registered arginfo exactly as Zend does, so this catches a
 * wrong row-0 required count or a parameter-name slip no Rust-side accessor can see. The table below is a LITERAL transcription of CONTRACT.md — the second, independent
 * statement of the contract — never derived from the Rust registration. The PHPStan stub
 * (`stubs/ripht-natives.php`) is held to the same live registration by name, count and
 * required count.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/native_registration.php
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
    'ripht_fd_shutdown_write' => [1, ['handle' => false]],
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
    'ripht_process_kill' => [1, ['pid' => false]],
    'ripht_process_reap' => [1, ['pid' => false]],
    'ripht_process_hard_exit' => [0, []],
    'ripht_duplex_open' => [1, ['endpoint' => false]],
    'ripht_fingerprint_mint' => [1, ['canonical_body' => false]],
    'ripht_fingerprint_verify' => [2, ['canonical_body' => false, 'fp' => false]],
    'ripht_process_memory' => [0, []],
    'ripht_offload_call' => [2, ['job' => false, 'input' => false]],
];

$assert(count($contract) === 28, 'the contract table lists all 28 natives');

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

/**
 * The PHPStan stub is the only source of each native's return shape, so it is checked against
 * the live registration rather than generated from it. A token scan reads every `ripht_*`
 * declaration's parameter names and which ones carry a default; the stub file is never loaded.
 * The required count follows Zend's rule: every parameter up to the last one without a default.
 *
 * @return array<string, array{names: list<string>, required: int}>
 */
$stubSignatures = static function (string $path) use (&$failures): array {
    $source = file_get_contents($path);
    if ($source === false) {
        $failures[] = "stub: cannot read {$path}";

        return [];
    }

    $tokens = array_values(array_filter(
        token_get_all($source),
        static fn (array|string $token): bool => !is_array($token)
            || !in_array($token[0], [T_WHITESPACE, T_COMMENT, T_DOC_COMMENT], true),
    ));
    $signatures = [];

    foreach ($tokens as $index => $token) {
        $nameToken = $tokens[$index + 1] ?? null;
        if (!is_array($token) || $token[0] !== T_FUNCTION || !is_array($nameToken) || $nameToken[0] !== T_STRING) {
            continue;
        }

        $name = $nameToken[1];
        if (!str_starts_with($name, 'ripht_')) {
            continue;
        }

        $depth = 0;
        $names = [];
        $defaults = [];
        for ($cursor = $index + 2; isset($tokens[$cursor]); $cursor++) {
            $current = $tokens[$cursor];
            if ($current === '(') {
                $depth++;
            } elseif ($current === ')' && --$depth === 0) {
                break;
            } elseif ($depth === 1 && is_array($current) && $current[0] === T_VARIABLE) {
                $names[] = substr($current[1], 1);
                $defaults[] = false;
            } elseif ($depth === 1 && $current === '=' && $defaults !== []) {
                $defaults[array_key_last($defaults)] = true;
            }
        }

        $lastRequired = array_search(false, array_reverse($defaults, true), true);
        if (isset($signatures[$name])) {
            $failures[] = "stub: {$name} is declared twice";
        }
        $signatures[$name] = [
            'names' => $names,
            'required' => $lastRequired === false ? 0 : $lastRequired + 1,
        ];
    }

    return $signatures;
};

/**
 * The six `ripht_reactor_*` process-events natives are registered but not consumed from PHP, so
 * the stub leaves them out (CONTRACT.md, "Stub lockstep"). Every other live native has a stub.
 */
$unstubbed = [
    'ripht_reactor_wait',
    'ripht_reactor_watch',
    'ripht_reactor_unwatch',
    'ripht_reactor_notify',
    'ripht_reactor_consume_work',
    'ripht_reactor_close',
];
$stub = $stubSignatures(dirname(__DIR__) . '/stubs/ripht-natives.php');
$live = array_values(array_filter(
    get_defined_functions()['internal'],
    static fn (string $function): bool => str_starts_with($function, 'ripht_'),
));

$assert(count($stub) === count($contract) - count($unstubbed), 'the stub declares ' . (count($contract) - count($unstubbed)) . ' natives, got ' . count($stub));

foreach ($stub as $name => ['names' => $names, 'required' => $required]) {
    if (in_array($name, $unstubbed, true)) {
        $failures[] = "stub: {$name} is a process-events native and stays out of the stub";

        continue;
    }

    if (!function_exists($name)) {
        $failures[] = "stub: {$name} has no live native";

        continue;
    }

    $reflection = new ReflectionFunction($name);
    $liveNames = array_map(
        static fn (ReflectionParameter $parameter): string => $parameter->getName(),
        $reflection->getParameters(),
    );
    $liveCount = $reflection->getNumberOfParameters();
    $liveRequired = $reflection->getNumberOfRequiredParameters();

    $assert(
        $names === $liveNames,
        "stub: {$name} parameter names [" . implode(', ', $names) . '], live [' . implode(', ', $liveNames) . ']',
    );
    $assert(count($names) === $liveCount, "stub: {$name} parameter count " . count($names) . ", live {$liveCount}");
    $assert($required === $liveRequired, "stub: {$name} required count {$required}, live {$liveRequired}");
}

foreach ($live as $name) {
    $assert(
        isset($stub[$name]) || in_array($name, $unstubbed, true),
        "stub: live native {$name} has no stub",
    );
}

echo json_encode([
    'ok' => $failures === [],
    'failures' => $failures,
], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
