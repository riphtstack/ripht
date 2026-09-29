<?php

declare(strict_types=1);

/**
 * RUNTIME — the console session against the real Ripht runtime, on a real pseudo-terminal.
 *
 * Each case under cases/ runs as `bin/ripht run <case>` and prints exactly one `RESULT:` line of
 * JSON. A case that needs a terminal runs under script(1), which gives the child a fresh pty as its
 * controlling terminal with the child in the foreground. PHP's own `['pty']` descriptor is not used:
 * it hands the child a pty that is not its controlling terminal, so the handler refuses the session.
 *
 * The developer's terminal is never involved. script(1) reads its stdin from a pipe this runner
 * owns, so it neither switches the outer terminal to raw mode nor forwards typed keys; and the pipe
 * stays open until the child exits, because BSD script(1) writes an end-of-file character into the
 * pty when its stdin reaches EOF, which would arrive at the session as a key. When this runner's own
 * stdin is a terminal, its `stty -g` is compared before and after the suite.
 *
 * script(1)'s exit status differs between BSD and util-linux, so it is not read: a case passes only
 * with exactly one well-formed `RESULT:` line and every check on it green.
 *
 * ```text
 * case
 * -> proc_open   off-tty: stdin /dev/null      pty: script(1), stdin a held-open pipe
 * -> keys        written to the pipe after the case's delay, when it has any
 * -> deadline    killed and failed past 20 s
 * -> RESULT      exactly one line, escape sequences and \r stripped, JSON decoded
 * -> checks      the case's own, plus alt-screen balance on the raw output for Alt sessions
 * ```
 *
 * Run (from the package root): composer run test:runtime
 */

$package = dirname(__DIR__, 2);
$ripht = "{$package}/bin/ripht";

if (!is_executable($ripht)) {
    fwrite(STDERR, "tests/runtime: {$ripht} is missing or not executable; build it by running `cargo xtask php-runtime` from the Ripht repository root\n");
    exit(1);
}

$script = trim((string) shell_exec('command -v script'));
if ($script === '') {
    fwrite(STDERR, "tests/runtime: script(1) is not on PATH; the pty cases need it to give the runtime a controlling terminal\n");
    exit(1);
}

/** @var list<string> $failures */
$failures = [];
$check = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * Runs one case to completion or to the deadline. Off a terminal the case reads /dev/null; on a pty
 * it runs under script(1) with stdin a pipe that receives `$keys` once `$keysAfter` seconds have
 * passed, and stays open until the child has exited.
 *
 * @return array{stdout: string, stderr: string, timedOut: bool}
 */
$run = static function (string $case, bool $pty, string $keys, float $keysAfter) use ($ripht, $script): array {
    $command = [$ripht, 'run', $case];
    if ($pty) {
        $command = PHP_OS_FAMILY === 'Darwin'
            ? [$script, '-q', '/dev/null', ...$command]
            : [$script, '-qec', implode(' ', array_map(escapeshellarg(...), $command)), '/dev/null'];
    }
    $stdin = $pty ? ['pipe', 'r'] : ['file', '/dev/null', 'r'];

    $process = proc_open($command, [0 => $stdin, 1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes);
    if (!is_resource($process)) {
        return ['stdout' => '', 'stderr' => 'proc_open failed', 'timedOut' => false, 'exitCode' => null];
    }

    $streams = [1 => $pipes[1], 2 => $pipes[2]];
    $captured = [1 => '', 2 => ''];
    foreach ([...$streams, ...($pty ? [$pipes[0]] : [])] as $stream) {
        stream_set_blocking($stream, false);
    }

    $start = microtime(true);
    $deadline = $start + 20.0;
    $timedOut = false;
    $exitedAt = null;
    $exitCode = null;
    while ($streams !== []) {
        $read = array_values($streams);
        $write = null;
        $except = null;
        if (stream_select($read, $write, $except, 0, 50_000) !== false) {
            foreach ($streams as $fd => $stream) {
                $chunk = fread($stream, 65536);
                if (is_string($chunk)) {
                    $captured[$fd] .= $chunk;
                }
                if (feof($stream)) {
                    unset($streams[$fd]);
                }
            }
        }

        if ($pty && $keys !== '' && microtime(true) - $start >= $keysAfter) {
            $written = fwrite($pipes[0], $keys);
            $keys = substr($keys, is_int($written) ? $written : 0);
        }

        $now = microtime(true);
        if ($exitedAt === null) {
            $status = proc_get_status($process);
            if (!$status['running']) {
                $exitedAt = $now;
                $exitCode = $status['exitcode'];
            }
        }
        if ($exitedAt !== null && $now - $exitedAt > 1.0) {
            break;
        }
        if ($now > $deadline) {
            proc_terminate($process, 9);
            $timedOut = true;
            break;
        }
    }

    // The child has exited but its last bytes can still be in flight through script(1) and the pipe:
    // drain every stream to end-of-file (bounded) before deciding what the case printed.
    if (!$timedOut) {
        foreach ($streams as $fd => $stream) {
            stream_set_blocking($stream, true);
            stream_set_timeout($stream, 5);
            $rest = stream_get_contents($stream);
            if (is_string($rest)) {
                $captured[$fd] .= $rest;
            }
        }
    }

    foreach ($pipes as $pipe) {
        fclose($pipe);
    }
    $closed = proc_close($process);

    return [
        'stdout' => $captured[1],
        'stderr' => $captured[2],
        'timedOut' => $timedOut,
        'exitCode' => $exitCode ?? $closed,
    ];
};

/**
 * The one `RESULT:` line in `$output`, decoded. Escape sequences and carriage returns are removed
 * first: the pty turns `\n` into `\r\n`, and the handler's own drawing can share the line. A raw
 * escape byte cannot sit inside the JSON, because json_encode writes it as `\u001b`.
 *
 * @return array<mixed>|string the decoded object, or why there is none
 */
$result = static function (string $output): array|string {
    $plain = preg_replace('/\x1b(?:\[[0-?]*[ -\/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\\\)|[()][0-9A-Za-z]|[@-_=>])/', '', $output) ?? $output;
    $plain = str_replace("\r", '', $plain);
    $lines = array_values(array_filter(
        explode("\n", $plain),
        static fn (string $line): bool => str_contains($line, 'RESULT:'),
    ));
    if (count($lines) !== 1) {
        return sprintf('%d RESULT: lines', count($lines));
    }
    $decoded = json_decode(substr($lines[0], strpos($lines[0], 'RESULT:') + 7), true);

    return is_array($decoded) ? $decoded : 'the RESULT: line is not a JSON object';
};

/**
 * Every case: whether it runs on a pty, whether its session is on the alternate screen, the keys
 * typed into it and when, and the checks on its decoded RESULT and raw stdout.
 *
 * @var array<string, array{pty: bool, alt: bool, keys: string, keysAfter: float, checks: \Closure(array<mixed>, string): void}> $cases
 */
/**
 * True when `stty -a` output shows canonical mode and echo on: the bare tokens `icanon` and `echo`,
 * never their `-icanon`/`-echo` negations.
 */
$cooked = static function (mixed $stty): bool {
    if (!is_string($stty)) {
        return false;
    }
    $tokens = preg_split('/\s+/', $stty) ?: [];

    return in_array('icanon', $tokens, true) && in_array('echo', $tokens, true);
};

$cases = [
    'off_tty_refusal' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $stdout) use ($check): void {
            $check(($r['opened'] ?? null) === false, 'off_tty_refusal: open() refuses off a terminal');
            $check(($r['class'] ?? null) === 'Ripht\\Console\\Native\\ConsoleFault', 'off_tty_refusal: the refusal is a ConsoleFault');
            $message = $r['message'] ?? null;
            $check(is_string($message) && str_contains($message, 'terminal_unavailable'), 'off_tty_refusal: the refusal names terminal_unavailable');
            $check(preg_match('/\ARESULT:[^\n]*\n\z/', $stdout) === 1, 'off_tty_refusal: stdout holds nothing but the RESULT line');
        },
    ],
    'carried_is_the_applications' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r) use ($check): void {
            $check(($r['carried'] ?? null) === 'app-env', 'carried_is_the_applications: the work sees the application\'s carried value');
        },
    ],
    'work_that_throws_still_closes' => [
        'pty' => true,
        'alt' => true,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r) use ($check, $cooked): void {
            $check(($r['caught'] ?? null) === true, 'work_that_throws_still_closes: the work\'s throw reaches the caller');
            $check($cooked($r['stty'] ?? null), 'work_that_throws_still_closes: the terminal is cooked as soon as session() returns');
        },
    ],
    'output_before_a_session_lands_first' => [
        'pty' => true,
        'alt' => true,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $output) use ($check): void {
            $early = strpos($output, 'EARLY-PARTIAL-LINE');
            $enter = strpos($output, "\x1b[?1049h");
            $check(
                $early !== false && $enter !== false && $early < $enter,
                'output_before_a_session_lands_first: the partial line reaches the terminal before the session opens',
            );
        },
    ],
    'last_render_reaches_the_terminal' => [
        'pty' => true,
        'alt' => true,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $output) use ($check, $cooked): void {
            $drawn = strpos($output, 'LAST-FRAME');
            $leave = strpos($output, "\x1b[?1049l");
            $held = strpos($output, 'HELD-ECHO');
            $check(
                $drawn !== false && $leave !== false && $drawn < $leave,
                'last_render_reaches_the_terminal: the frame rendered last is drawn before the session ends',
            );
            $check(
                $held !== false && $leave !== false && $held > $leave,
                'last_render_reaches_the_terminal: output echoed inside the session lands after the terminal is restored',
            );
            $check($cooked($r['stty'] ?? null), 'last_render_reaches_the_terminal: the terminal is cooked as soon as session() returns');
        },
    ],
    'input_takes_typed_keys' => [
        'pty' => true,
        'alt' => false,
        'keys' => "abc\r",
        'keysAfter' => 1.0,
        'checks' => static function (array $r) use ($check, $cooked): void {
            $check(($r['answer'] ?? null) === 'abc', 'input_takes_typed_keys: typing abc then Enter answers abc');
            $check($cooked($r['stty'] ?? null), 'input_takes_typed_keys: the terminal is cooked after the prompt');
        },
    ],
    'select_follows_arrow_keys' => [
        'pty' => true,
        'alt' => false,
        'keys' => "\x1b[B\x1b[B\r",
        'keysAfter' => 1.0,
        'checks' => static function (array $r) use ($check, $cooked): void {
            $check(($r['answer'] ?? null) === 'three', 'select_follows_arrow_keys: Down, Down, Enter picks the third choice');
            $check($cooked($r['stty'] ?? null), 'select_follows_arrow_keys: the terminal is cooked after the prompt');
        },
    ],
    'confirm_takes_y' => [
        'pty' => true,
        'alt' => false,
        'keys' => "y\r",
        'keysAfter' => 1.0,
        'checks' => static function (array $r) use ($check, $cooked): void {
            $check(($r['answer'] ?? null) === true, 'confirm_takes_y: y then Enter confirms');
            $check($cooked($r['stty'] ?? null), 'confirm_takes_y: the terminal is cooked after the prompt');
        },
    ],
    'ctrl_c_cancels_the_prompt' => [
        'pty' => true,
        'alt' => true,
        'keys' => "\x03",
        'keysAfter' => 1.0,
        'checks' => static function (array $r) use ($check, $cooked): void {
            $check(is_string($r['caught'] ?? null), 'ctrl_c_cancels_the_prompt: the cancellation reaches the script');
            $check($cooked($r['stty'] ?? null), 'ctrl_c_cancels_the_prompt: the terminal is cooked when the script sees the cancellation');
        },
    ],
    'spinner_returns_its_work' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $output) use ($check, $cooked): void {
            $check(($r['result'] ?? null) === 'done', 'spinner_returns_its_work: the work\'s result comes back');
            $check(str_contains($output, 'Working'), 'spinner_returns_its_work: the spinner is drawn while the work runs');
            $check($cooked($r['stty'] ?? null), 'spinner_returns_its_work: the terminal is cooked after the spinner');
        },
    ],
    'resize_arrives_as_an_event' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r) use ($check): void {
            $check(($r['size'] ?? null) === ['columns' => 100, 'rows' => 30], 'resize_arrives_as_an_event: the new size arrives as a ResizeEvent');
        },
    ],
    'over_cap_render_refuses_before_emitting' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r) use ($check): void {
            $check(($r['refused'] ?? null) === true, 'over_cap_render_refuses_before_emitting: a render past the frame cap is refused');
            $check(($r['after_ok'] ?? null) === true, 'over_cap_render_refuses_before_emitting: the next render goes through');
        },
    ],
    'undrained_events_end_the_session' => [
        'pty' => true,
        'alt' => false,
        'keys' => str_repeat('x', 3000),
        'keysAfter' => 0.4,
        'checks' => static function (array $r) use ($check, $cooked): void {
            $check(($r['faulted'] ?? null) === true, 'undrained_events_end_the_session: the render after the flood faults');
            $check($cooked($r['stty'] ?? null), 'undrained_events_end_the_session: the terminal is cooked as soon as session() returns');
        },
    ],
];

$outerTty = stream_isatty(STDIN);
$outerBefore = $outerTty ? shell_exec('stty -g') : null;

/** @var array<string, array<mixed>|string> $results */
$results = [];
foreach ($cases as $name => $case) {
    $ran = $run("{$package}/tests/runtime/cases/{$name}.php", $case['pty'], $case['keys'], $case['keysAfter']);
    if ($ran['timedOut']) {
        $check(false, "{$name}: finishes within 20 s");

        continue;
    }

    $decoded = $result($ran['stdout']);
    $results[$name] = $decoded;
    if (is_string($decoded)) {
        $check(false, sprintf(
            '%s: prints one well-formed RESULT line (%s); exit %s; stderr: %s; last output: %s',
            $name,
            $decoded,
            var_export($ran['exitCode'], true),
            trim($ran['stderr']),
            json_encode(substr($ran['stdout'], -2048)),
        ));

        continue;
    }

    ($case['checks'])($decoded, $ran['stdout']);

    if ($case['alt']) {
        $enter = strpos($ran['stdout'], "\x1b[?1049h");
        $leave = strpos($ran['stdout'], "\x1b[?1049l");
        $check(
            $enter !== false && $leave !== false && $enter < $leave
                && substr_count($ran['stdout'], "\x1b[?1049h") === substr_count($ran['stdout'], "\x1b[?1049l"),
            "{$name}: the alternate screen is entered before it is left, as often as it is left",
        );
    }
}

if ($outerTty) {
    $check(shell_exec('stty -g') === $outerBefore, 'the terminal this runner was started from is unchanged');
}

$summary = ['ok' => $failures === [], 'failures' => $failures];
if ($failures !== []) {
    $summary['results'] = $results;
}

echo json_encode($summary, JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES), "\n";
exit($failures === [] ? 0 : 1);
