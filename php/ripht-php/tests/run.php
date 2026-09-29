<?php

declare(strict_types=1);

/**
 * The stage runner (`composer test`). It runs every stage script under `tests/` and every
 * example under `examples/`, each in its own host process, prints one PASS/FAIL line per
 * stage and a summary, and exits non-zero when any stage fails. There is no filter: the
 * gate is always the whole suite.
 *
 * Every `tests/c*.php` is a stage, discovered by glob. Stages run under the real host
 * (`bin/ripht run`) except the three that need the test host: c18 and c23 open its
 * `echo` endpoint, and c13b needs a host started without a fingerprint secret. c24 reads
 * the console session fixture from `RIPHT_C24_CONFIG`. c17 drives the host's std streams
 * directly (see `Check::StdStreaming`).
 *
 * The hosts and the fixture copy are build outputs: `cargo xtask php-runtime` writes
 * them. The runner refuses to start when any of them is missing.
 */

namespace Ripht\Tests\Runner;

require __DIR__ . '/Runner/Host.php';
require __DIR__ . '/Runner/Check.php';
require __DIR__ . '/Runner/Stage.php';
require __DIR__ . '/Runner/Capture.php';

const STAGE_TIMEOUT_SECONDS = 60;
const TAIL_BYTES = 2_048;

$root = dirname(__DIR__);
$fixture = "{$root}/tests/fixtures/session-config.json";

$missing = array_filter([
    Host::Ripht->path($root) => is_file(Host::Ripht->path($root)) && is_executable(Host::Ripht->path($root)),
    Host::TestHost->path($root) => is_file(Host::TestHost->path($root)) && is_executable(Host::TestHost->path($root)),
    $fixture => is_file($fixture),
], static fn(bool $present): bool => !$present);
if ($missing !== []) {
    $lines = implode("\n", array_map(static fn(string $path): string => "  missing: {$path}", array_keys($missing)));
    fwrite(STDERR, <<<TEXT
        REFUSED: the stage runner needs the hosts and fixture that `cargo xtask php-runtime` builds.
        {$lines}
        Run from the Ripht workspace root: cargo xtask php-runtime (or: cargo run -p xtask -- php-runtime)

        TEXT);
    exit(2);
}
if (!is_file("{$root}/vendor/autoload.php")) {
    fwrite(STDERR, "REFUSED: {$root}/vendor/autoload.php is missing. Run: composer -d {$root} install\n");
    exit(2);
}

$specialStages = [
    'c13b' => Stage::report('tests/c13b_fingerprint_fail_closed.php', Host::TestHost, ['--no-fp-secret']),
    'c18' => Stage::report('tests/c18_duplex.php', Host::TestHost),
    'c23' => Stage::report('tests/c23_endpoint_registry.php', Host::TestHost),
    'c17' => Stage::stdStreaming('tests/c17_std_streaming.php'),
    'c24' => Stage::report('tests/c24_console_endpoint.php', env: ['RIPHT_C24_CONFIG' => $fixture]),
];

$scripts = glob("{$root}/tests/c*.php") ?: [];
usort($scripts, static fn(string $a, string $b): int => strnatcmp(basename($a), basename($b)));

$stages = array_map(
    static function (string $path) use ($specialStages): Stage {
        $id = strstr(basename($path), '_', true) ?: basename($path, '.php');

        return $specialStages[$id] ?? Stage::report('tests/' . basename($path));
    },
    $scripts,
);
array_push(
    $stages,
    Stage::example('examples/plain_app.php', '"sources"'),
    Stage::example('examples/streaming.php', '"streamed_count"'),
    Stage::example('examples/worker_pool.php', '"refused"'),
    Stage::example('examples/supervision.php', 'cancelled:Deadline'),
    Stage::example('examples/capabilities.php', 'Good day, Grace.'),
    Stage::example('examples/remote_call.php', 'PONG:PING'),
    Stage::example('examples/interop.php', 'amp-coroutine-ran'),
    Stage::example('examples/config_resolution.php', '"secret_masked"'),
);

$tail = static function (string $label, string $bytes): string {
    $text = trim(strlen($bytes) > TAIL_BYTES ? '…' . substr($bytes, -TAIL_BYTES) : $bytes);
    if ($text === '') {
        return "    {$label}: (empty)\n";
    }

    return "    {$label}:\n" . preg_replace('/^/m', '      ', $text) . "\n";
};

$width = max(array_map(static fn(Stage $stage): int => strlen($stage->name()), $stages));
$failed = [];
foreach ($stages as $stage) {
    $capture = Capture::of($stage, $root, STAGE_TIMEOUT_SECONDS);
    $failure = $stage->check->judge($stage, $capture);
    $host = $stage->host === Host::TestHost ? 'test-host' : 'ripht';
    $line = sprintf('%-4s  %-' . $width . 's  %-9s  %6s s', $failure === null ? 'PASS' : 'FAIL', $stage->name(), $host, $capture->seconds());
    if ($failure === null) {
        echo $line, "\n";
        continue;
    }
    $failed[] = $stage->name();
    echo $line, "  {$failure}\n", $tail('stdout', $capture->stdout);
    if ($stage->check !== Check::StdStreaming) {
        echo $tail('stderr', $capture->stderr);
    }
}

$total = count($stages);
$passed = $total - count($failed);
echo "\n{$passed}/{$total} stages passed";
echo $failed === [] ? "\n" : '; FAILED: ' . implode(', ', $failed) . "\n";
exit($failed === [] ? 0 : 1);
