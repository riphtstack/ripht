<?php

declare(strict_types=1);

/**
 * How `Runtime::run` ends a process whose root cancel leaves `run()` uncaught. Each case runs
 * a small script in its own `ripht run` child and judges its exit status, stdout and stderr:
 *   a) interrupt_exits_130_quietly — `Context::interrupt()`, then a cancellable park: 130,
 *      nothing on stdout or stderr
 *   b) terminate_exits_143_quietly — the root cancelled with `Terminate`, as the signal
 *      watch cancels it: 143, nothing on stdout or stderr
 *   c) explicit_cancel_stays_a_fatal — `cancel()` ends with PHP's uncaught `CancelSignal`
 *      fatal and status 255
 *   d) deadline_stays_a_fatal — a park past a deadline ends with the uncaught
 *      `CancelSignal(Deadline)` fatal and status 255
 *   e) a_caught_interrupt_returns_normally — `$main` catches the interrupt and returns: 0,
 *      with its own output
 *   f) sigint_exits_130_quietly — a real SIGINT to a child parked in `Time::sleep` (Unix):
 *      the host ends by the signal, which a shell reports as 130, with nothing written
 *   g) sigterm_exits_143_quietly — a real SIGTERM to the same child (Unix): 143, quietly
 *   h) teardown_runs_before_the_quiet_exit — `onReap` hooks and `finally` blocks print their
 *      markers before the 130
 *   i) a_caller_can_still_catch_the_interrupt — a `try` around `run()` reads the cause and
 *      the process exits 0
 *   j) another_uncaught_throwable_stays_a_fatal — a caller that catches the interrupt and
 *      throws something else ends with PHP's own fatal for it
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/interrupt_exit.php
 */

require __DIR__ . '/../vendor/autoload.php';

$failures = [];
$skipped = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$scratch = sys_get_temp_dir() . DIRECTORY_SEPARATOR . 'ripht-interrupt-exit-' . getmypid();
if (!is_dir($scratch)) {
    mkdir($scratch, 0o700, true);
}
$autoload = var_export(dirname(__DIR__) . '/vendor/autoload.php', true);

/**
 * Write `$body` as a child script that loads the package, start it under this host with
 * `ripht run`, and let `$whileRunning` act on the live process. Returns the status as a
 * shell reports it (128 plus the signal for a child that ended by one) and both streams
 * once the child exits, or null for a status if it outlives 20 s.
 *
 * @param null|\Closure(resource, string): void $whileRunning
 * @return array{status: ?int, stdout: string, stderr: string}
 */
$runChild = static function (string $name, string $body, ?\Closure $whileRunning = null) use ($scratch, $autoload): array {
    $script = "{$scratch}/{$name}.php";
    $out = "{$scratch}/{$name}.out";
    $err = "{$scratch}/{$name}.err";
    file_put_contents($script, "<?php\n\ndeclare(strict_types=1);\n\nrequire {$autoload};\n\n{$body}\n");
    $process = proc_open(
        [PHP_BINARY, 'run', $script],
        [0 => ['pipe', 'r'], 1 => ['file', $out, 'w'], 2 => ['file', $err, 'w']],
        $pipes,
    );
    if (!is_resource($process)) {
        return ['status' => null, 'stdout' => '', 'stderr' => 'proc_open failed'];
    }
    fclose($pipes[0]);
    if ($whileRunning !== null) {
        $whileRunning($process, $out);
    }

    $status = null;
    $deadline = hrtime(true) + 20_000_000_000;
    while (hrtime(true) < $deadline) {
        $state = proc_get_status($process);
        if (!$state['running']) {
            $status = $state['signaled'] ? 128 + $state['termsig'] : $state['exitcode'];
            break;
        }
        usleep(10_000);
    }
    if ($status === null) {
        proc_terminate($process, 9);
    }
    proc_close($process);

    return [
        'status' => $status,
        'stdout' => (string) file_get_contents($out),
        'stderr' => (string) file_get_contents($err),
    ];
};

/** One line describing a child's result, for a failure label. */
$seen = static fn (array $r): string => 'status ' . var_export($r['status'], true)
    . ', stdout ' . json_encode(substr($r['stdout'], 0, 200))
    . ', stderr ' . json_encode(substr($r['stderr'], 0, 200));

$uses = <<<'PHP'
    use Ripht\Contract\Context;
    use Ripht\Outcome\CancelCause;
    use Ripht\Runtime\CancelSignal;
    use Ripht\Runtime\Context as RuntimeContext;
    use Ripht\Runtime\Runtime;
    use Ripht\Runtime\Scheduler;
    use Ripht\Time;
    PHP;

$case = 'a) interrupt_exits_130_quietly';
$r = $runChild('interrupt', $uses . <<<'PHP'

    new Runtime()->run(static function (Context $c): void {
        $c->interrupt();
        Time::sleep(5.0);
    });
    echo "after run\n";
    PHP);
$assert($r['status'] === 130 && $r['stdout'] === '' && $r['stderr'] === '', "{$case}: 130 with empty streams ({$seen($r)})");

$case = 'b) terminate_exits_143_quietly';
$r = $runChild('terminate', $uses . <<<'PHP'

    new Runtime()->run(static function (Context $c): void {
        assert($c instanceof RuntimeContext);
        $c->cancelWith(CancelCause::Terminate);
        Time::sleep(5.0);
    });
    echo "after run\n";
    PHP);
$assert($r['status'] === 143 && $r['stdout'] === '' && $r['stderr'] === '', "{$case}: 143 with empty streams ({$seen($r)})");

$fatal = static fn (array $r, string $cause): bool => $r['status'] === 255
    && str_contains($r['stdout'] . $r['stderr'], 'Uncaught Ripht\Runtime\CancelSignal: ripht: context cancelled (' . $cause . ')');

$case = 'c) explicit_cancel_stays_a_fatal';
$r = $runChild('explicit', $uses . <<<'PHP'

    new Runtime()->run(static function (Context $c): void {
        $c->cancel();
        Time::sleep(5.0);
    });
    PHP);
$assert($fatal($r, 'Explicit'), "{$case}: the uncaught CancelSignal(Explicit) fatal, 255 ({$seen($r)})");

$case = 'd) deadline_stays_a_fatal';
$r = $runChild('deadline', $uses . <<<'PHP'

    new Runtime()->run(static function (Context $c): void {
        $fiber = \Fiber::getCurrent();
        assert($fiber !== null && $c instanceof RuntimeContext);
        Scheduler::current()->bindContext($fiber, $c->withDeadline(0.05));
        Time::sleep(5.0);
    });
    PHP);
$assert($fatal($r, 'Deadline'), "{$case}: the uncaught CancelSignal(Deadline) fatal, 255 ({$seen($r)})");

$case = 'e) a_caught_interrupt_returns_normally';
$r = $runChild('caught', $uses . <<<'PHP'

    $value = new Runtime()->run(static function (Context $c): string {
        $c->interrupt();
        try {
            Time::sleep(5.0);
        } catch (CancelSignal $signal) {
            echo "back on {$signal->cause->name}\n";
        }

        return 'returned';
    });
    echo "{$value}\n";
    PHP);
$assert(
    $r['status'] === 0 && $r['stdout'] === "back on Interrupt\nreturned\n" && $r['stderr'] === '',
    "{$case}: 0 with the app's own output ({$seen($r)})",
);

$parked = $uses . <<<'PHP'

    new Runtime()->run(static function (Context $c): void {
        echo "parked\n";
        Time::sleep(15.0);
    });
    echo "after run\n";
    PHP;

/** Deliver `$signal` once the child has printed that it is parked inside `run()`. */
$signalWhenParked = static fn (int $signal): \Closure => static function ($process, string $out) use ($signal): void {
    $deadline = hrtime(true) + 10_000_000_000;
    while (hrtime(true) < $deadline && !str_contains((string) @file_get_contents($out), "parked\n")) {
        usleep(10_000);
    }
    proc_terminate($process, $signal);
};

if (PHP_OS_FAMILY === 'Windows') {
    $skipped[] = 'f) sigint_exits_130_quietly: Windows delivers no SIGINT to the host';
    $skipped[] = 'g) sigterm_exits_143_quietly: Windows delivers no SIGTERM to the host';
} else {
    $case = 'f) sigint_exits_130_quietly';
    $r = $runChild('sigint', $parked, $signalWhenParked(2));
    $assert($r['status'] === 130 && $r['stdout'] === "parked\n" && $r['stderr'] === '', "{$case}: 130, only the parked marker ({$seen($r)})");

    $case = 'g) sigterm_exits_143_quietly';
    $r = $runChild('sigterm', $parked, $signalWhenParked(15));
    $assert($r['status'] === 143 && $r['stdout'] === "parked\n" && $r['stderr'] === '', "{$case}: 143, only the parked marker ({$seen($r)})");
}

$case = 'h) teardown_runs_before_the_quiet_exit';
$r = $runChild('teardown', $uses . <<<'PHP'

    try {
        new Runtime()->run(static function (Context $c): void {
            $c->onReap(static function (): void {
                echo "root reaped\n";
            });
            $c->child()->onReap(static function (): void {
                echo "child reaped\n";
            });
            $c->spawn(static function (): void {
                try {
                    Time::sleep(5.0);
                } finally {
                    echo "spawned unwound\n";
                }
            });
            Time::sleep(0.02);
            $c->interrupt();
            Time::sleep(5.0);
        });
    } finally {
        echo "caller unwound\n";
    }
    PHP);
$assert($r['status'] === 130 && $r['stderr'] === '', "{$case}: 130 with empty stderr ({$seen($r)})");
foreach (['spawned unwound', 'child reaped', 'root reaped', 'caller unwound'] as $marker) {
    $assert(str_contains($r['stdout'], "{$marker}\n"), "{$case}: stdout holds '{$marker}' ({$seen($r)})");
}

$case = 'i) a_caller_can_still_catch_the_interrupt';
$r = $runChild('caller_catches', $uses . <<<'PHP'

    try {
        new Runtime()->run(static function (Context $c): void {
            $c->interrupt();
            Time::sleep(5.0);
        });
    } catch (CancelSignal $signal) {
        echo "caught {$signal->cause->name}\n";
    }
    PHP);
$assert($r['status'] === 0 && $r['stdout'] === "caught Interrupt\n" && $r['stderr'] === '', "{$case}: 0, the caller read the cause ({$seen($r)})");

$case = 'j) another_uncaught_throwable_stays_a_fatal';
$r = $runChild('caller_rethrows', $uses . <<<'PHP'

    try {
        new Runtime()->run(static function (Context $c): void {
            $c->interrupt();
            Time::sleep(5.0);
        });
    } catch (CancelSignal) {
        throw new \RuntimeException('after the interrupt');
    }
    PHP);
$assert(
    $r['status'] === 255 && str_contains($r['stdout'] . $r['stderr'], 'Uncaught RuntimeException: after the interrupt'),
    "{$case}: PHP's own fatal, 255 ({$seen($r)})",
);

foreach (glob("{$scratch}/*") ?: [] as $file) {
    unlink($file);
}
rmdir($scratch);

echo json_encode(['ok' => $failures === [], 'failures' => $failures, 'skipped' => $skipped], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
