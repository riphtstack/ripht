<?php

declare(strict_types=1);

namespace Ripht\Tests\Runner;

/**
 * How a finished stage process is judged. `judge()` returns null on PASS and the reason
 * otherwise; every check requires exit code 0 first.
 *
 * `Report` reads the JSON report a stage script prints last and requires `ok === true`.
 * A report may list `skipped` cases this host cannot exercise; the runner prints each one.
 * `Marker` is the example contract: stdout contains the example's result marker.
 * `StdStreaming` is the std-streaming gate: the stdout sentinels and report, plus the
 * 2 MiB `i % 251` payload framed on stderr and compared byte-exact.
 */
enum Check
{
    case Report;
    case Marker;
    case StdStreaming;

    private const string STDIN_INPUT = 'STD-STDIN-INPUT-bytes';
    private const string ERR_BEGIN = "STD-ERR-BEGIN\n";
    private const string ERR_END = "\nSTD-ERR-END";
    private const int PAYLOAD_LEN = 2 * 1024 * 1024;
    private const int STDERR_HOLD_MS = 150;

    /** @var list<string> */
    private const array STDOUT_SENTINELS = [
        'STD-STDOUT-MARKER;',
        'STD-STDIN-OK',
        'STD-BACKPRESSURE-PARKED',
        'STD-REOPEN-OK',
    ];

    /** Bytes written to the child's stdin before it is closed. */
    public function stdin(): string
    {
        return $this === self::StdStreaming ? self::STDIN_INPUT : '';
    }

    /** How long stderr stays unread after spawn, so a large stderr write parks. */
    public function stderrHoldMs(): int
    {
        return $this === self::StdStreaming ? self::STDERR_HOLD_MS : 0;
    }

    public function judge(Stage $stage, Capture $capture): ?string
    {
        if ($capture->timedOut) {
            return "timed out after {$capture->seconds()} s";
        }
        if ($capture->signal !== null) {
            return "killed by signal {$capture->signal}";
        }
        if ($capture->exitCode !== 0) {
            return "exit code {$capture->exitCode}";
        }

        return match ($this) {
            self::Report => self::reportFailure($capture->stdout),
            self::Marker => str_contains($capture->stdout, $stage->marker)
                ? null
                : "stdout is missing the marker {$stage->marker}",
            self::StdStreaming => self::streamingFailure($capture),
        };
    }

    /**
     * The cases a stage's report lists as `skipped`, each a reason string.
     *
     * @return list<string>
     */
    public static function skipped(string $stdout): array
    {
        $skipped = self::lastReport($stdout)['skipped'] ?? [];

        return is_array($skipped) ? array_values(array_filter($skipped, is_string(...))) : [];
    }

    private static function reportFailure(string $stdout): ?string
    {
        $report = self::lastReport($stdout);
        if ($report === null) {
            return 'stdout carries no JSON report';
        }

        return ($report['ok'] ?? null) === true ? null : 'the JSON report has ok !== true';
    }

    private static function streamingFailure(Capture $capture): ?string
    {
        $missing = array_find(
            self::STDOUT_SENTINELS,
            static fn(string $sentinel): bool => !str_contains($capture->stdout, $sentinel),
        );
        if ($missing !== null) {
            return "stdout is missing {$missing}";
        }
        $reportFailure = self::reportFailure($capture->stdout);
        if ($reportFailure !== null) {
            return $reportFailure;
        }

        $begin = strpos($capture->stderr, self::ERR_BEGIN);
        if ($begin === false) {
            return 'stderr is missing the BEGIN sentinel';
        }
        $payloadStart = $begin + strlen(self::ERR_BEGIN);
        $end = strpos($capture->stderr, self::ERR_END, $payloadStart);
        if ($end === false) {
            return 'stderr is missing the END sentinel';
        }
        $payload = substr($capture->stderr, $payloadStart, $end - $payloadStart);
        if (strlen($payload) !== self::PAYLOAD_LEN) {
            return sprintf('stderr payload is %d bytes, expected %d', strlen($payload), self::PAYLOAD_LEN);
        }

        return $payload === self::expectedPayload() ? null : 'stderr payload differs from i % 251';
    }

    /**
     * The report is the last pretty-printed JSON object on stdout; a stage may print
     * sentinel lines before it. Candidates are tried from the last line that opens an
     * object backward, so the first one that decodes is the final report.
     *
     * @return array<mixed>|null
     */
    private static function lastReport(string $stdout): ?array
    {
        $offset = strlen($stdout);
        while ($offset > 0) {
            $open = strrpos($stdout, '{', $offset - strlen($stdout) - 1);
            if ($open === false) {
                return null;
            }
            $offset = $open;
            if ($open !== 0 && $stdout[$open - 1] !== "\n") {
                continue;
            }
            $decoded = json_decode(trim(substr($stdout, $open)), true);
            if (is_array($decoded)) {
                return $decoded;
            }
        }

        return null;
    }

    private static function expectedPayload(): string
    {
        $cycle = implode(array_map(chr(...), range(0, 250)));

        return substr(str_repeat($cycle, intdiv(self::PAYLOAD_LEN, 251) + 1), 0, self::PAYLOAD_LEN);
    }
}
