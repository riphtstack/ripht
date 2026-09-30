<?php

declare(strict_types=1);

/**
 * The runtime test harness: running one case under the real Ripht runtime, off a terminal or on a
 * script(1) pty, and reading its one `RESULT:` line. Shared by the regression suite (run.php) and the
 * render measurements (measure.php).
 */

/**
 * Runs one case to completion or to the deadline. Off a terminal the case reads /dev/null; on a pty
 * it runs under script(1) with stdin a pipe that receives `$keys` once `$keysAfter` seconds have
 * passed, and stays open until the child has exited.
 *
 * `$steps` sequence keys on output instead of time: each `[marker, keys]` pair sends its keys once
 * the marker appears in stdout after the point where the previous step's marker was seen, so a case
 * under load is never typed at before it is ready.
 *
 * `$signals` send a signal the same way: each `[marker, signal]` goes, once its marker appears, to the
 * process the case named by printing `PID:<pid>` before its session opened.
 *
 * `$reportExit` runs the case under `sh -c`, which prints `EXIT:<status>` and then `stty -a` for the same
 * terminal after the case ends, however it ended. The shell leads the pty's session, so the terminal
 * outlives the case: macOS revokes a pty once its session leader exits, and a killed case can report
 * nothing itself.
 *
 * @param list<array{string, string}> $steps
 * @param list<array{string, int}> $signals
 * @return array{stdout: string, stderr: string, timedOut: bool, exitCode: int|null, signalledAt: float|null, exitedAt: float|null}
 */
function runtime_case(string $ripht, string $script, string $case, bool $pty, string $keys, float $keysAfter, array $steps = [], array $signals = [], bool $reportExit = false): array
{
    $command = [$ripht, 'run', $case];
    if ($reportExit) {
        $run = implode(' ', array_map(escapeshellarg(...), $command));
        $command = ['sh', '-c', "{$run}; echo \"EXIT:\$?\"; stty -a"];
    }
    if ($pty) {
        $command = PHP_OS_FAMILY === 'Darwin'
            ? [$script, '-q', '/dev/null', ...$command]
            : [$script, '-qec', implode(' ', array_map(escapeshellarg(...), $command)), '/dev/null'];
    }
    $stdin = $pty ? ['pipe', 'r'] : ['file', '/dev/null', 'r'];

    $process = proc_open($command, [0 => $stdin, 1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes);
    if (!is_resource($process)) {
        return ['stdout' => '', 'stderr' => 'proc_open failed', 'timedOut' => false, 'exitCode' => null, 'signalledAt' => null, 'exitedAt' => null];
    }

    $streams = [1 => $pipes[1], 2 => $pipes[2]];
    $captured = [1 => '', 2 => ''];
    foreach ([...$streams, ...($pty ? [$pipes[0]] : [])] as $stream) {
        stream_set_blocking($stream, false);
    }

    $start = microtime(true);
    $deadline = $start + 20.0;
    $seen = 0;
    $typed = '';
    $signalSeen = 0;
    $signalledAt = null;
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

        if ($pty && $steps !== []) {
            $at = strpos($captured[1], $steps[0][0], $seen);
            if ($at !== false) {
                $seen = $at + strlen($steps[0][0]);
                $typed .= $steps[0][1];
                array_shift($steps);
            }
        }
        if ($signals !== []) {
            $at = strpos($captured[1], $signals[0][0], $signalSeen);
            if ($at !== false && preg_match('/PID:(\d+)/', $captured[1], $pid) === 1) {
                $signalSeen = $at + strlen($signals[0][0]);
                posix_kill((int) $pid[1], $signals[0][1]);
                $signalledAt = microtime(true);
                array_shift($signals);
            }
        }
        if ($pty && $typed !== '') {
            $written = fwrite($pipes[0], $typed);
            $typed = substr($typed, is_int($written) ? $written : 0);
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

    // Both streams at end-of-file before a status poll saw the exit: the child's end closed as it
    // exited, so that is when it ended.
    $exitedAt ??= $timedOut ? null : microtime(true);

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
        'signalledAt' => $signalledAt,
        'exitedAt' => $exitedAt,
    ];
}

/**
 * The one `RESULT:` line in `$output`, decoded. Escape sequences and carriage returns are removed
 * first: the pty turns `\n` into `\r\n`, and the handler's own drawing can share the line. A raw
 * escape byte cannot sit inside the JSON, because json_encode writes it as `\u001b`.
 *
 * @return array<mixed>|string the decoded object, or why there is none
 */
function runtime_result(string $output): array|string
{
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
}
