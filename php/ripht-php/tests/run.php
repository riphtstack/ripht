<?php

declare(strict_types=1);

/**
 * The stage runner (`composer test`). It runs every stage script under `tests/` and every
 * example under `examples/`, each in its own host process, prints one PASS/FAIL line per
 * stage (and a SKIP line for each case a passing stage reports as skipped) and a summary,
 * and exits non-zero when any stage fails. There is no filter: the
 * gate is always the whole suite.
 *
 * Every `tests/*.php` except this runner is a stage, discovered by glob and run in name
 * order. Stages run under the real host (`bin/ripht run`) except the eleven that need the
 * test host: `duplex`, `duplex_finish`, `duplex_flush`, `duplex_release`, `duplex_virtual_time` and
 * `endpoint_registry` open its `echo` endpoint, `hold` injects signal frames through its own watch, `offload` calls its offload jobs, `signals` and
 * `shielded_signals` need a host with no `signals` endpoint, and `fingerprint_fail_closed` needs a host started without a
 * fingerprint secret.
 * `console_endpoint` reads the console session fixture from
 * `RIPHT_CONSOLE_SESSION_CONFIG`. `std_streaming` drives the host's std streams directly
 * (see `Check::StdStreaming`).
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
    'fingerprint_fail_closed' => Stage::report('tests/fingerprint_fail_closed.php', Host::TestHost, ['--no-fp-secret']),
    'duplex' => Stage::report('tests/duplex.php', Host::TestHost),
    'duplex_finish' => Stage::report('tests/duplex_finish.php', Host::TestHost),
    'duplex_flush' => Stage::report('tests/duplex_flush.php', Host::TestHost),
    'duplex_release' => Stage::report('tests/duplex_release.php', Host::TestHost),
    'duplex_virtual_time' => Stage::report('tests/duplex_virtual_time.php', Host::TestHost),
    'endpoint_registry' => Stage::report('tests/endpoint_registry.php', Host::TestHost),
    'hold' => Stage::report('tests/hold.php', Host::TestHost, timeoutSeconds: 20),
    'hold_children' => Stage::report('tests/hold_children.php', timeoutSeconds: 30),
    'offload' => Stage::report('tests/offload.php', Host::TestHost),
    'signals' => Stage::report('tests/signals.php', Host::TestHost),
    'shielded_signals' => Stage::report('tests/shielded_signals.php', Host::TestHost),
    'std_streaming' => Stage::stdStreaming('tests/std_streaming.php'),
    'console_endpoint' => Stage::report('tests/console_endpoint.php', env: ['RIPHT_CONSOLE_SESSION_CONFIG' => $fixture]),
];

$scripts = array_values(array_filter(
    glob("{$root}/tests/*.php") ?: [],
    static fn(string $path): bool => basename($path) !== basename(__FILE__),
));
usort($scripts, static fn(string $a, string $b): int => strcmp(basename($a), basename($b)));

$stages = array_map(
    static function (string $path) use ($specialStages): Stage {
        $id = basename($path, '.php');

        return $specialStages[$id] ?? Stage::report("tests/{$id}.php");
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
    Stage::example('examples/fiber_local.php', '"mixed": false'),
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
$skipped = 0;
foreach ($stages as $stage) {
    $capture = Capture::of($stage, $root, $stage->timeoutSeconds ?? STAGE_TIMEOUT_SECONDS);
    $failure = $stage->check->judge($stage, $capture);
    $host = $stage->host === Host::TestHost ? 'test-host' : 'ripht';
    $line = sprintf('%-4s  %-' . $width . 's  %-9s  %6s s', $failure === null ? 'PASS' : 'FAIL', $stage->name(), $host, $capture->seconds());
    if ($failure === null) {
        echo $line, "\n";
        foreach (Check::skipped($capture->stdout) as $case) {
            echo "      SKIP  {$case}\n";
            $skipped++;
        }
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
echo $skipped === 0 ? '' : "; {$skipped} case(s) skipped";
echo $failed === [] ? "\n" : '; FAILED: ' . implode(', ', $failed) . "\n";
exit($failed === [] ? 0 : 1);
