<?php

declare(strict_types=1);

namespace Ripht\Tests\Runner;

/**
 * One stage process, run to completion: its exit status and everything it wrote.
 *
 * The host is spawned from an argument list (no shell). stdin receives the check's input
 * and is closed at once, so a stage that reads stdin sees EOF. stdout and stderr are
 * drained together until both close; stderr is left unread for the check's hold window
 * first, which lets a large stderr write fill the pipe and park. A stage that has not
 * finished by the deadline is killed and reported as timed out.
 */
class Capture
{
    private const int SELECT_SLICE_US = 50_000;
    private const int CHUNK = 65_536;

    private function __construct(
        private(set) int $exitCode,
        private(set) ?int $signal,
        private(set) bool $timedOut,
        private(set) string $stdout,
        private(set) string $stderr,
        private(set) int $elapsedNs,
    ) {}

    public static function of(
        Stage $stage,
        string $root,
        int $timeoutSeconds,
    ): self {
        $started = hrtime(true);
        $process = proc_open(
            $stage->host->command($root, "{$root}/{$stage->script}", $stage->args),
            [0 => ['pipe', 'r'], 1 => ['pipe', 'w'], 2 => ['pipe', 'w']],
            $pipes,
            $root,
            array_replace(getenv(), $stage->env),
        );
        if (!is_resource($process)) {
            return new self(
                exitCode: -1,
                signal: null,
                timedOut: false,
                stdout: '',
                stderr: 'proc_open failed',
                elapsedNs: 0,
            );
        }

        /** @var array{0: resource, 1: resource, 2: resource} $pipes */
        fwrite($pipes[0], $stage->check->stdin());
        fclose($pipes[0]);

        $deadline = $started + $timeoutSeconds * 1_000_000_000;
        $stderrFrom = $started + $stage->check->stderrHoldMs() * 1_000_000;
        $open = [1 => $pipes[1], 2 => $pipes[2]];
        $bytes = [1 => '', 2 => ''];
        foreach ($open as $pipe) {
            stream_set_blocking($pipe, false);
        }

        $timedOut = false;
        while ($open !== []) {
            $now = hrtime(true);
            if ($now >= $deadline) {
                $timedOut = true;
                break;
            }
            $watched = $now >= $stderrFrom ? $open : array_diff_key($open, [2 => true]);
            if ($watched === []) {
                usleep(min(self::SELECT_SLICE_US, intdiv($stderrFrom - $now, 1_000) + 1));
                continue;
            }
            $read = array_values($watched);
            $write = null;
            $except = null;
            if (stream_select($read, $write, $except, 0, self::SELECT_SLICE_US) === false) {
                break;
            }
            foreach ($watched as $fd => $pipe) {
                if (!in_array($pipe, $read, true)) {
                    continue;
                }
                $chunk = fread($pipe, self::CHUNK);
                if ($chunk === false || ($chunk === '' && feof($pipe))) {
                    fclose($pipe);
                    unset($open[$fd]);
                    continue;
                }
                $bytes[$fd] .= $chunk;
            }
        }

        [$exitCode, $signal, $timedOut] = self::reap($process, $deadline, $timedOut);
        foreach ($open as $pipe) {
            fclose($pipe);
        }
        proc_close($process);

        return new self(
            exitCode: $exitCode,
            signal: $signal,
            timedOut: $timedOut,
            stdout: $bytes[1],
            stderr: $bytes[2],
            elapsedNs: hrtime(true) - $started,
        );
    }

    public function seconds(): string
    {
        return sprintf('%.2f', $this->elapsedNs / 1e9);
    }

    /**
     * Waits for the host to exit (it may close its pipes before it does), killing it on
     * the deadline. The exit status is read from `proc_get_status`, which caches it once
     * the process has exited.
     *
     * @param resource $process
     * @return array{int, ?int, bool}
     */
    private static function reap(
        mixed $process,
        int|float $deadline,
        bool $timedOut,
    ): array {
        while (!$timedOut) {
            $status = proc_get_status($process);
            if (!$status['running']) {
                return [
                    $status['exitcode'],
                    $status['signaled'] ? $status['termsig'] : null,
                    false,
                ];
            }
            if (hrtime(true) >= $deadline) {
                $timedOut = true;
                break;
            }
            usleep(5_000);
        }
        proc_terminate($process, 9);

        return [-1, null, true];
    }
}
