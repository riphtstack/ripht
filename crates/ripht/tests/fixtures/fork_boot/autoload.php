<?php

declare(strict_types=1);

namespace Ripht\Runtime;

// Recorded while this file loads, so a test can tell whether the host's
// auto_prepend_file ran before the autoload file was required.
$GLOBALS['ripht_autoload_saw_prepend'] = defined('RIPHT_TEST_PREPENDED');

/**
 * A stand-in for the runtime library's fork-child entry, so the floor's fork is
 * tested without that library. It reads one length-prefixed init frame from the
 * inherited handle and replies with one JSON frame describing what the child saw.
 */
final class ForkChild
{
    public static function main(): int
    {
        $handle = getenv('RIPHT_FORK_CHILD_HANDLE');

        if ($handle === false) {
            return 96;
        }

        $handle = (int) $handle;
        $init = self::readFrame($handle);

        if ($init === null) {
            return 95;
        }

        /** @var array{body: string, fp: string, needle: string, nested?: bool} $wire */
        $wire = json_decode($init, true, 8, JSON_THROW_ON_ERROR);
        $reply = json_encode([
            'init' => base64_encode($init),
            'marker_absent' => getenv('RIPHT_FORK_CHILD') === false,
            'fd_absent' => getenv('RIPHT_FORK_CHILD_FD') === false,
            'secret_env_absent' => getenv('RIPHT_FP_SECRET') === false,
            'needle_in_environ' => self::environContains($wire['needle']),
            'stdin_is_dev_null' => self::stdinIsDevNull(),
            'verify' => ripht_fingerprint_verify($wire['body'], $wire['fp']),
            'mint' => ripht_fingerprint_mint($wire['body']),
            'ini' => self::iniSnapshot(),
            'prepended' => defined('RIPHT_TEST_PREPENDED') ? constant('RIPHT_TEST_PREPENDED') : null,
            'prepend_global_p' => $GLOBALS['p'] ?? null,
            'prepend_saw_p' => $GLOBALS['seen'] ?? null,
            'autoload_saw_prepend' => $GLOBALS['ripht_autoload_saw_prepend'] ?? null,
            'grandchild' => ($wire['nested'] ?? false) ? self::runGrandchild() : null,
            'pid' => getmypid(),
            'owned' => function_exists('floor_test_owned') ? floor_test_owned() : null,
        ], JSON_THROW_ON_ERROR);

        return self::writeFrame($handle, $reply) ? 0 : 94;
    }

    /** @return array<string, string|false> */
    public static function iniSnapshot(): array
    {
        $snapshot = [
            'sapi' => PHP_SAPI,
            'php_binary' => PHP_BINARY,
            'server_software' => $_SERVER['SERVER_SOFTWARE'] ?? null,
            'server_api' => self::serverApi(),
        ];

        foreach (['auto_prepend_file', 'memory_limit', 'display_errors', 'html_errors', 'max_execution_time'] as $name) {
            $snapshot[$name] = ini_get($name);
        }

        // A CLI request overrides `max_execution_time` to 0 for its own run, so the
        // value the engine started with is only visible as the global value.
        $snapshot['max_execution_time_startup'] = ini_get_all(null, true)['max_execution_time']['global_value'];

        return $snapshot;
    }

    /** `phpinfo()`'s Server API line, which shows the SAPI's pretty name. */
    private static function serverApi(): ?string
    {
        ob_start();
        phpinfo(INFO_GENERAL);
        $info = (string) ob_get_clean();

        return preg_match('/Server API\s*(?:=>|<\/td><td class="v">)\s*([^<\n]*)/', $info, $match) === 1
            ? trim($match[1])
            : null;
    }

    /**
     * Forks one more child (not nested again) and returns what it replied, so a test
     * can see the INI a grandchild starts with.
     *
     * @return array<string, mixed>
     */
    private static function runGrandchild(): array
    {
        $run = ripht_process_run();

        if (($run['ok'] ?? false) !== true) {
            return ['run' => $run];
        }

        $init = json_encode(['body' => 'grandchild', 'fp' => '', 'needle' => ''], JSON_THROW_ON_ERROR);
        $wrote = self::writeFrame($run['handle'], $init);
        $reply = $wrote ? self::readFrame($run['handle']) : null;
        $reaped = ripht_process_reap($run['pid']);

        return [
            'exit' => $reaped['exit'] ?? $reaped,
            'reply' => $reply === null ? null : json_decode($reply, true),
        ];
    }

    private static function environContains(string $needle): bool
    {
        if ($needle === '') {
            return false;
        }

        foreach (getenv() as $name => $value) {
            if (str_contains((string) $name, $needle) || str_contains($value, $needle)) {
                return true;
            }
        }

        return false;
    }

    private static function stdinIsDevNull(): bool
    {
        $stdin = fstat(STDIN);
        $null = stat('/dev/null');

        return $stdin !== false
            && $null !== false
            && $stdin['dev'] === $null['dev']
            && $stdin['ino'] === $null['ino'];
    }

    private static function readFrame(int $handle): ?string
    {
        $prefix = self::readExact($handle, 4);

        if ($prefix === null) {
            return null;
        }

        /** @var array{1: int} $length */
        $length = unpack('N', $prefix);

        return self::readExact($handle, $length[1]);
    }

    private static function readExact(int $handle, int $length): ?string
    {
        $buffer = '';

        while (strlen($buffer) < $length) {
            $read = ripht_fd_read($handle, $length - strlen($buffer));

            if (($read['ok'] ?? false) !== true || $read['data'] === '') {
                return null;
            }

            $buffer .= $read['data'];
        }

        return $buffer;
    }

    private static function writeFrame(int $handle, string $body): bool
    {
        $frame = pack('N', strlen($body)) . $body;

        while ($frame !== '') {
            $written = ripht_fd_write($handle, $frame);

            if (($written['ok'] ?? false) !== true) {
                return false;
            }

            $frame = substr($frame, $written['written']);
        }

        return true;
    }
}
