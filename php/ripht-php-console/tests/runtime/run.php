<?php

declare(strict_types=1);

/*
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
 * Run from the package root with `composer run test:runtime:unix`.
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

require __DIR__ . '/harness.php';

/**
 * @param list<array{string, string}> $steps
 * @param list<array{string, int}> $signals
 * @return array{status: int, output: string, result: array<mixed>}
 */
$run = static function (string $case, bool $pty, string $keys, float $keysAfter, array $steps, array $signals, bool $reportExit) use ($ripht, $script): array {
    $steps = array_map(static function (mixed $step): array {
        if (!is_array($step) || count($step) !== 2 || !is_string($step[0] ?? null) || !is_string($step[1] ?? null)) {
            throw new \LogicException('runtime steps must contain two strings');
        }

        return [$step[0], $step[1]];
    }, array_values($steps));
    $signals = array_map(static function (mixed $signal): array {
        if (!is_array($signal) || count($signal) !== 2 || !is_string($signal[0] ?? null) || !is_int($signal[1] ?? null)) {
            throw new \LogicException('runtime signals must contain a string and an integer');
        }

        return [$signal[0], $signal[1]];
    }, array_values($signals));

    return runtime_case($ripht, $script, $case, $pty, $keys, $keysAfter, $steps, $signals, $reportExit);
};
$result = runtime_result(...);

/**
 * Every case: whether it runs on a pty, whether its session is on the alternate screen, the keys
 * typed into it and when, and the checks on its decoded RESULT and raw stdout.
 *
 * A case ended by a signal prints no RESULT line (`'result' => false`); its checks read the raw output,
 * where the wrapping shell (`reportExit`) printed `EXIT:<status>` and the terminal's modes, and the
 * harness's timing.
 *
 * @var array<string, array{pty: bool, alt: bool, keys: string, keysAfter: float, steps?: list<array{string, string}>, signals?: list<array{string, int}>, reportExit?: bool, result?: bool, checks: \Closure(array<mixed>, string, array<string, mixed>): void}> $cases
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

/**
 * After `$marker`, the run ended with `EXIT:$status`, the alternate screen was left and the cursor shown
 * again, and the terminal the shell read afterwards is cooked.
 */
$restored = static function (string $name, string $output, string $marker, int $status) use ($check, $cooked): void {
    $from = strpos($output, $marker);
    $after = $from === false ? '' : substr($output, $from);
    $check(preg_match('/EXIT:(\d+)/', $after, $exit) === 1 && (int) $exit[1] === $status, "{$name}: the run ends by the signal, status {$status} (" . ($exit[1] ?? 'none') . ')');
    $check(str_contains($after, "\x1b[?1049l"), "{$name}: the alternate screen is left after the signal");
    $check(str_contains($after, "\x1b[?25h"), "{$name}: the cursor is shown again after the signal");
    $modes = strstr($after, 'EXIT:');
    $check($modes !== false && $cooked(str_replace("\r", '', $modes)), "{$name}: the terminal is cooked once the run has ended");
};

$cases = [
    'capture_session_runs_the_real_path_off_a_terminal' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $stdout) use ($check): void {
            $name = 'capture_session_runs_the_real_path_off_a_terminal';
            $lines = static fn (mixed $text): array => is_string($text) ? explode("\n", rtrim($text, "\n")) : [];
            $tall = $lines($r['tall'] ?? null);
            $short = $lines($r['short'] ?? null);
            $check(count($tall) === 29 && str_starts_with($tall[0], 'HINT') && str_starts_with($tall[28], 'FOOT'), "{$name}: at 80 x 30 the fit lines frame a 27-line listing");
            $check(count($short) === 11 && str_starts_with($short[0], 'HINT') && str_starts_with($short[10], 'FOOT'), "{$name}: after the resize to 12 rows the frame is 11 lines");
            $check(array_all($short, static fn (string $line): bool => mb_strwidth($line, 'UTF-8') <= 60), "{$name}: after the resize every line fits 60 columns");
            $key = $r['key'] ?? null;
            $check(is_array($key) && $key['code'] === 'Down' && $key['seq'] === $key['pressed'], "{$name}: the press comes back as Down with its id");
            $resize = $r['resize'] ?? null;
            $check(is_array($resize) && $resize['columns'] === 60 && $resize['rows'] === 12 && $resize['seq'] === $resize['sent'], "{$name}: the resize comes back with its id");
            $check(is_string($r['report'] ?? null) && str_contains($r['report'], 'all systems nominal'), "{$name}: the report renders through capture");
            $check(!str_contains((string) json_encode($r), '\\u001b'), "{$name}: no frame carries an escape sequence");
        },
    ],
    'capture_unread_events_fail_by_name' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $stdout) use ($check): void {
            $name = 'capture_unread_events_fail_by_name';
            $check(($r['faulted'] ?? null) === true, "{$name}: an unread events channel ends the session with a ConsoleFault");
            $message = $r['message'] ?? '';
            $detail = is_string($message) ? $message : json_encode($message);
            $check(is_string($message) && (str_contains($message, 'event channel filled') || str_contains($message, 'peer_stalled')), "{$name}: the fault names the overflow ({$detail})");
            $check(is_float($r['seconds'] ?? null) && $r['seconds'] < 10.0, "{$name}: it fails promptly, not by a timeout");
        },
    ],
    'capture_sessions_keep_no_php_heap' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $stdout) use ($check): void {
            $grew = $r['grew'] ?? null;
            $check(is_int($grew) && $grew <= 4 * 1024, 'capture_sessions_keep_no_php_heap: 1000 closed sessions grow the heap by at most 4 KiB (' . json_encode($grew) . ' bytes)');
            $check(($r['clock_states'] ?? null) === 0, 'capture_sessions_keep_no_php_heap: no closed session leaves a clock state (' . json_encode($r['clock_states'] ?? null) . ')');
        },
    ],
    'capture_runs_on_virtual_time' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $stdout) use ($check): void {
            $name = 'capture_runs_on_virtual_time';
            $check(is_numeric($r['slept'] ?? null) && abs((float) $r['slept'] - 1.0) < 1e-6, "{$name}: a sleep with nothing owed moves the virtual clock exactly 1 s (" . json_encode($r['slept'] ?? null) . ')');
            $check(($r['key_seq'] ?? null) === ($r['pressed'] ?? false), "{$name}: the press comes back with its id");
            $check(is_string($r['text'] ?? null) && str_contains($r['text'], 'after the key'), "{$name}: the frame shows the render made after the key");
            $check(($r['timer_fired_before_the_frame'] ?? null) === false, "{$name}: no virtual timer overtakes a press and its frame");
            $check(is_numeric($r['real_seconds'] ?? null) && (float) $r['real_seconds'] < 5.0, "{$name}: it runs on virtual time, not real time (" . json_encode($r['real_seconds'] ?? null) . ' s)');
        },
    ],
    'capture_sessions_close_on_virtual_time' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $stdout) use ($check): void {
            $check(($r['failed'] ?? null) === 0, 'capture_sessions_close_on_virtual_time: 100 deterministic closes all succeed (' . json_encode($r['last'] ?? null) . ')');
        },
    ],
    'capture_close_after_an_unread_press' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $stdout) use ($check): void {
            $check(($r['failed'] ?? null) === 0, 'capture_close_after_an_unread_press: 100 closes with a key event in flight all succeed (' . json_encode($r['last'] ?? null) . ')');
        },
    ],
    'capture_stuck_hold_fails_by_name' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $stdout) use ($check): void {
            $name = 'capture_stuck_hold_fails_by_name';
            $faults = $r['faults'] ?? [];
            $check(is_array($faults) && count($faults) === 2, "{$name}: the next call and the close both throw (" . json_encode($faults) . ')');
            $check(is_array($faults) && array_all($faults, static fn (mixed $f): bool => is_string($f) && str_contains($f, 'held the virtual clock')), "{$name}: each fault names the held clock");
            $check(is_numeric($r['seconds'] ?? null) && (float) $r['seconds'] < 5.0, "{$name}: it fails at the limit, not by a timeout");
        },
    ],
    'capture_work_failure_beats_close_failure' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r) use ($check): void {
            $check(
                ($r['caught'] ?? null) === [true, \RuntimeException::class, 'work failed'],
                'capture_work_failure_beats_close_failure: the work failure remains primary when close also fails',
            );
            $check(
                is_array($r['closed'] ?? null)
                    && ($r['closed'][0] ?? null) === \Ripht\Console\Native\ConsoleFault::class
                    && is_string($r['closed'][1] ?? null)
                    && str_starts_with($r['closed'][1], 'the console session'),
                'capture_work_failure_beats_close_failure: cleanup attempted close before returning the work failure',
            );
        },
    ],
    'ctrl_c_at_a_prompt_exits_130_quietly' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'result' => false,
        'checks' => static function (array $r, string $stdout, array $ran) use ($check): void {
            $name = 'ctrl_c_at_a_prompt_exits_130_quietly';
            $check(($ran['exitCode'] ?? null) === 130, "{$name}: the process exits 130 (" . json_encode($ran['exitCode'] ?? null) . ')');
            $stderr = $ran['stderr'] ?? null;
            $stderr = is_string($stderr) ? $stderr : '';
            $check(trim($stdout) === '' && trim($stderr) === '', "{$name}: nothing is printed (" . json_encode(substr($stdout . $stderr, 0, 200)) . ')');
        },
    ],
    'ctrl_c_interrupts_every_prompt' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $stdout) use ($check): void {
            foreach (['confirm', 'input', 'multiselect', 'number', 'path', 'select', 'tree'] as $prompt) {
                $child = $r[$prompt] ?? null;
                $check(is_array($child) && $child['status'] === 130 && $child['output'] === '', "ctrl_c_interrupts_every_prompt: {$prompt} exits 130 quietly (" . json_encode($child) . ')');
            }
        },
    ],
    'off_tty_refusal' => [
        'pty' => false,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $stdout) use ($check): void {
            $check(($r['opened'] ?? null) === false, 'off_tty_refusal: open() refuses off a terminal');
            $check(($r['class'] ?? null) === \Ripht\Console\Native\ConsoleFault::class, 'off_tty_refusal: the refusal is a ConsoleFault');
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
    'tall_list_fits_the_terminal' => [
        'pty' => true,
        'alt' => false,
        'keys' => str_repeat("\x1b[B", 150) . "\r",
        'keysAfter' => 1.0,
        'checks' => static function (array $r, string $output) use ($check): void {
            $check(($r['answer'] ?? null) === 'item-151', 'tall_list_fits_the_terminal: 150 Downs then Enter picks item-151');
            preg_match_all('/\x1b\[(\d+)F/', $output, $rewinds);
            $deepest = $rewinds[1] === [] ? 0 : max(array_map(intval(...), $rewinds[1]));
            $check($deepest <= 23, "tall_list_fits_the_terminal: no repaint rewinds above the top of 24 rows (deepest {$deepest})");
            $frames = explode("\x1b[J", $output);
            array_shift($frames);
            $tallest = $frames === [] ? 0 : max(array_map(static fn (string $f): int => substr_count($f, "\n"), $frames));
            $check($tallest <= 23, "tall_list_fits_the_terminal: every frame fits in 23 lines (tallest {$tallest})");
            $check(str_contains($output, 'more'), 'tall_list_fits_the_terminal: the window counts the hidden items');
        },
    ],
    'regions_compose_one_frame' => [
        'pty' => true,
        'alt' => false,
        'keys' => " \r",
        'keysAfter' => 2.5,
        'checks' => static function (array $r, string $output) use ($check): void {
            $check(($r['answer'] ?? null) === ['auth'], 'regions_compose_one_frame: Space then Enter reach the list in its region');
            $check(($r['spinner_closed_first'] ?? null) === true, 'regions_compose_one_frame: the spinner\'s region closed while the list kept focus');
            $listed = strpos($output, 'PICK-FEATURES');
            $frames = explode("\x1b[J", $listed === false ? '' : substr($output, $listed));
            $spinning = array_filter($frames, static fn (string $f): bool => str_contains($f, 'LOADING-DEFAULTS'));
            $check($spinning !== [], 'regions_compose_one_frame: the spinner is drawn alongside the list');
            $check(
                array_filter($spinning, static fn (string $f): bool => !str_contains($f, 'PICK-FEATURES')) === [],
                'regions_compose_one_frame: no spinner repaint draws over the list',
            );
        },
    ],
    'region_close_wakes_its_reader' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r) use ($check): void {
            $check(($r['woke'] ?? null) === 'closed', 'region_close_wakes_its_reader: a fiber parked on the region wakes with ChannelClosed');
            $check(($r['brand_closed'] ?? null) === true, 'region_close_wakes_its_reader: brand() refuses after the region closes');
        },
    ],
    'focus_returns_when_a_region_closes' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'steps' => [['B-READY', 'x'], ['A-READY', 'y']],
        'checks' => static function (array $r) use ($check): void {
            $check(($r['second'] ?? null) === 'x', 'focus_returns_when_a_region_closes: the region that subscribed last gets the key');
            $check(($r['first'] ?? null) === 'y', 'focus_returns_when_a_region_closes: focus returns to the earlier region once it closes');
        },
    ],
    'spinner_turns_while_work_holds_the_cpu' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $output) use ($check): void {
            $glyphs = array_filter(
                ["\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}", "\u{2807}", "\u{280f}"],
                static fn (string $glyph): bool => str_contains($output, $glyph),
            );
            $check(count($glyphs) >= 5, sprintf('spinner_turns_while_work_holds_the_cpu: the engine turns the spinner through PHP\'s busy second (%d distinct frames)', count($glyphs)));
        },
    ],
    'progress_moves_while_work_holds_the_cpu' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $output) use ($check): void {
            preg_match_all('/(\d+)%/', $output, $percents);
            $distinct = count(array_unique($percents[1]));
            $check($distinct >= 5, "progress_moves_while_work_holds_the_cpu: the bar advances during PHP's busy second ({$distinct} distinct percentages)");
            $check($distinct <= 40, "progress_moves_while_work_holds_the_cpu: 1000 reports are not 1000 writes ({$distinct} distinct percentages)");
        },
    ],
    'ignored_events_emit_nothing' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'steps' => [['IGNORE-LIST', str_repeat("\x1b[B", 5) . "\r"]],
        'checks' => static function (array $r) use ($check): void {
            $check(($r['answer'] ?? null) === 'three', 'ignored_events_emit_nothing: five Downs then Enter pick the last item');
            $emits = $r['emits'] ?? null;
            $check($emits === 3, 'ignored_events_emit_nothing: only the three distinct views are sent (' . json_encode($emits) . ' emits)');
        },
    ],
    'batch_sends_one_frame' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $output) use ($check): void {
            $check(($r['batched'] ?? null) === 1, 'batch_sends_one_frame: seven region changes in one batch send one frame (' . json_encode($r['batched'] ?? null) . ')');
            $check(($r['loose'] ?? null) === 7, 'batch_sends_one_frame: the same changes outside a batch send seven (' . json_encode($r['loose'] ?? null) . ')');
            $check(($r['nested'] ?? null) === 1, 'batch_sends_one_frame: a nested batch sends once, at its outermost end (' . json_encode($r['nested'] ?? null) . ')');
            $check(($r['thrown'] ?? null) === 1 && ($r['caught'] ?? null) === true, 'batch_sends_one_frame: a batch that throws still sends its changes, then rethrows');
            $batchedFrame = array_filter(explode("\x1b[J", $output), static fn (string $f): bool => str_contains($f, 'BATCHED-PANEL-0'));
            $check(
                $batchedFrame !== [] && str_contains((string) reset($batchedFrame), 'BATCHED-PANEL-6'),
                'batch_sends_one_frame: the one batched frame carries every region',
            );
        },
    ],
    'styled_spans_reach_the_terminal' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $output) use ($check): void {
            $sgr = static fn (string $part): ?string => preg_match('/(\x1b\[[0-9;]*m)' . $part . '\x1b\[0m/', $output, $m) === 1 ? $m[1] : null;
            $accent = $sgr('SPAN-ACCENT');
            $muted = $sgr('SPAN-MUTED');
            $error = $sgr('SPAN-ERROR');
            $check($accent !== null && $muted !== null && $error !== null, 'styled_spans_reach_the_terminal: each styled part is wrapped in its own style and a reset');
            $check(
                $accent !== null && $muted !== null && $error !== null && count(array_unique([$accent, $muted, $error])) === 3,
                'styled_spans_reach_the_terminal: the three roles draw in three different styles',
            );
        },
    ],
    'layout_holds_its_cells_through_a_resize' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'steps' => [['FULL-WIDTH-ROW', str_repeat("\x1b[B", 10)]],
        'checks' => static function (array $r, string $output) use ($check): void {
            $check(($r['active'] ?? null) === 10, 'layout_holds_its_cells_through_a_resize: ten Downs reach the list in its pane');
            $visible = static fn (string $line): string => (string) preg_replace('/\x1b\[[0-9;?]*[A-Za-z]/', '', $line);
            $pieces = explode("\x1b[J", $output);
            $last = (string) end($pieces);
            $lines = array_filter(array_map($visible, explode("\n", str_replace("\r", '', $last))), static fn (string $l): bool => trim($l) !== '');
            $widths = array_map(static fn (string $line): int => mb_strwidth($line, 'UTF-8'), $lines);
            $widest = $widths === [] ? 0 : max($widths);
            $check($lines !== [] && $widest <= 60, 'layout_holds_its_cells_through_a_resize: every line of the re-laid-out frame fits 60 columns');
            $facts = array_values(array_filter($lines, static fn (string $l): bool => str_contains($l, 'FACT-VALUE')));
            $check($facts !== [] && mb_strpos($facts[0], 'queue', 0, 'UTF-8') >= 36, 'layout_holds_its_cells_through_a_resize: the facts pane moves to its new column');
            $check(str_contains($last, 'item-10'), 'layout_holds_its_cells_through_a_resize: the list keeps its active item after the resize');
        },
    ],
    'a_fit_line_heads_a_growing_list' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'checks' => static function (array $r, string $output) use ($check): void {
            $check(($r['drawn'] ?? null) === 1, 'a_fit_line_heads_a_growing_list: the session ran');
            $visible = static fn (string $piece): array => array_values(array_filter(
                explode("\n", (string) preg_replace('/\x1b\[[0-9;?]*[A-Za-z]/', '', str_replace("\r", '', $piece))),
                static fn (string $l): bool => trim($l) !== '' && ! str_starts_with($l, 'RESULT:'),
            ));
            $pieces = explode("\x1b[J", $output);
            $frames = array_values(array_filter($pieces, static fn (string $p): bool => str_contains($p, 'HINT-LINE')));
            $first = $frames === [] ? [] : $visible($frames[0]);
            $check($first !== [] && str_starts_with($first[0], 'HINT-LINE'), 'a_fit_line_heads_a_growing_list: the hint line is first, at the left edge');
            $check($first !== [] && str_starts_with((string) end($first), 'FOOTER-LINE'), 'a_fit_line_heads_a_growing_list: the footer line is last, at the left edge');
            $check(count($first) === 29 && in_array('  … 25 more lines', $first, true), 'a_fit_line_heads_a_growing_list: the listing takes the 27 lines between (' . count($first) . ' lines)');
            $resized = $visible((string) end($pieces));
            $check(
                $resized !== [] && in_array('  … 43 more lines', $resized, true) && str_starts_with((string) end($resized), 'FOOTER-LINE'),
                'a_fit_line_heads_a_growing_list: after the resize the fit lines keep one line each and the listing takes the rest (' . implode(' / ', $resized) . ')',
            );
        },
    ],
    'sigterm_mid_prompt_restores' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'signals' => [['SIGNAL-TARGET', SIGTERM]],
        'reportExit' => true,
        'result' => false,
        'checks' => static function (array $r, string $output) use ($restored): void {
            $restored('sigterm_mid_prompt_restores', $output, 'SIGNAL-TARGET', 143);
        },
    ],
    'sigint_mid_prompt_restores' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'signals' => [['SIGNAL-TARGET', SIGINT]],
        'reportExit' => true,
        'result' => false,
        'checks' => static function (array $r, string $output) use ($restored): void {
            $restored('sigint_mid_prompt_restores', $output, 'SIGNAL-TARGET', 130);
        },
    ],
    'sigterm_in_busy_php_restores' => [
        'pty' => true,
        'alt' => false,
        'keys' => '',
        'keysAfter' => 0.0,
        'signals' => [['BUSY-TARGET', SIGTERM]],
        'reportExit' => true,
        'result' => false,
        'checks' => static function (array $r, string $output, array $ran) use ($check, $restored): void {
            $restored('sigterm_in_busy_php_restores', $output, 'BUSY-TARGET', 143);
            $took = is_float($ran['signalledAt'] ?? null) && is_float($ran['exitedAt'] ?? null) ? $ran['exitedAt'] - $ran['signalledAt'] : null;
            $check($took !== null && $took < 3.0, 'sigterm_in_busy_php_restores: the forced exit ends the run within 3 s of the signal (' . ($took === null ? 'untimed' : round($took, 2) . ' s') . ')');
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
    $ran = $run("{$package}/tests/runtime/cases/{$name}.php", $case['pty'], $case['keys'], $case['keysAfter'], $case['steps'] ?? [], $case['signals'] ?? [], $case['reportExit'] ?? false);
    if ($ran['timedOut']) {
        $check(false, "{$name}: finishes within 20 s");

        continue;
    }

    if (($case['result'] ?? true) === false) {
        ($case['checks'])([], $ran['stdout'], $ran);

        continue;
    }

    $decoded = $result($ran['stdout']);
    $results[$name] = $decoded;
    if (is_string($decoded)) {
        $check(false, sprintf(
            '%s: prints one well-formed RESULT line (%s); exit %s; stderr: %s; uncaught or last output: %s',
            $name,
            $decoded,
            var_export($ran['exitCode'], true),
            trim($ran['stderr']),
            json_encode(preg_match('/Uncaught [^\n]*/', $ran['stdout'], $uncaught) === 1 ? $uncaught[0] : substr($ran['stdout'], -2048)),
        ));

        continue;
    }

    ($case['checks'])($decoded, $ran['stdout'], $ran);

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
