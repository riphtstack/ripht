<?php

declare(strict_types=1);

/*
 * RENDER MEASUREMENTS — numbers for how the console spends frames, bytes and wakeups, taken from the real
 * runtime on a real pseudo-terminal. Not a pass/fail suite: it prints one JSON document so a change's
 * effect is shown by comparing two runs.
 *
 * ```text
 * spinner_idle     PHP frames, bytes and loop wakes for a one-second spinner; spinner glyphs drawn
 * spinner_busy     spinner glyphs drawn while PHP holds the CPU for one second
 * two_components   repaints that show the multi-select, the spinner, or both, when both run in one session
 * tall_list        the tallest frame and the deepest rewind for a 200-item select on 24 rows
 * list_payload     body bytes and encode time for a list of 100, 1k and 10k items
 * ```
 *
 * Run (from the package root): composer run measure:render
 */

$package = dirname(__DIR__, 2);
$ripht = "{$package}/bin/ripht";
$script = trim((string) shell_exec('command -v script'));

if (!is_executable($ripht) || $script === '') {
    fwrite(STDERR, "tests/runtime/measure: needs bin/ripht (`cargo xtask php-runtime` from the Ripht repository root) and script(1)\n");
    exit(1);
}

require __DIR__ . '/harness.php';

/** The spinner's frame glyphs, as the engine draws them. */
const SPINNER_GLYPHS = ["\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}", "\u{2807}", "\u{280f}"];

/** How many spinner glyphs appear in `$output`. */
$glyphs = static fn (string $output): int => array_sum(array_map(
    static fn (string $glyph): int => substr_count($output, $glyph),
    SPINNER_GLYPHS,
));

/**
 * The output split at each repaint: every repaint clears from the cursor down (`ESC [ J`) before it
 * writes, so each piece after one is one drawn frame.
 *
 * @return list<string>
 */
$frames = static function (string $output): array {
    $pieces = explode("\x1b[J", $output);
    array_shift($pieces);

    return $pieces;
};

$measure = static function (string $name, bool $pty, string $keys = '', float $keysAfter = 0.0) use ($ripht, $script): array {
    $ran = runtime_case($ripht, $script, __DIR__ . "/measure/{$name}.php", $pty, $keys, $keysAfter);
    $decoded = runtime_result($ran['stdout']);

    return [$ran['stdout'], is_array($decoded) ? $decoded : ['error' => $decoded, 'exit' => $ran['exitCode']]];
};

$report = [];

[$output, $r] = $measure('spinner_idle', true);
$report['spinner_idle'] = $r + ['glyphs_drawn' => $glyphs($output)];

[$output, $r] = $measure('spinner_busy', true);
$report['spinner_busy'] = $r + ['glyphs_drawn' => $glyphs($output)];

[$output, $r] = $measure('two_components', true, "\r", 2.5);
$pieces = $frames($output);
$report['two_components'] = $r + [
    'repaints' => count($pieces),
    'with_list' => count(array_filter($pieces, static fn (string $p): bool => str_contains($p, 'PICK-FEATURES'))),
    'with_spinner' => count(array_filter($pieces, static fn (string $p): bool => str_contains($p, 'LOADING-DEFAULTS'))),
    'with_both' => count(array_filter($pieces, static fn (string $p): bool => str_contains($p, 'PICK-FEATURES') && str_contains($p, 'LOADING-DEFAULTS'))),
];

[$output, $r] = $measure('tall_list', true, str_repeat("\x1b[B", 5) . "\r", 1.0);
preg_match_all('/\x1b\[(\d+)F/', $output, $rewinds);
$report['tall_list'] = $r + [
    'terminal_rows' => 24,
    'tallest_frame_lines' => max(array_map(static fn (string $p): int => substr_count($p, "\n"), $frames($output) ?: [''])),
    'deepest_rewind' => $rewinds[1] === [] ? 0 : max(array_map(intval(...), $rewinds[1])),
];

[, $r] = $measure('list_payload', false);
$report['list_payload'] = $r;

echo json_encode($report, JSON_PRETTY_PRINT | JSON_UNESCAPED_UNICODE) . "\n";
