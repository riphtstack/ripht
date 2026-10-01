<?php

declare(strict_types=1);

/**
 * How a crossing's child ends and who reaps it.
 *   1) A runProcess cancelled by its deadline leaves no child: on Unix the pid is gone from
 *      the process table (ESRCH, so neither running nor a zombie); on Windows the floor has
 *      waited on the child's handle and holds nothing left to reap, and no process runs
 *      under the pid. The child never ran PHP shutdown.
 *   2) A successful runProcess leaves no child either, and its child also skipped PHP
 *      shutdown: it replied, then hard-exited.
 *   3) The cancel path's two steps, run against a live spawn: the child dies by SIGKILL
 *      (Windows: TerminateProcess, exit code 1) and the reap reports it. A kill after that
 *      reap sends nothing and answers ok.
 *   4) Kill and reap refuse a pid the floor did not spawn, without signaling or waiting.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/process_natives.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Contract\Context;
use Ripht\Fixtures\MarksShutdown;
use Ripht\Native\Forking;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Completed;
use Ripht\Runtime\Runtime;

const ESRCH_ERRNO = 3;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$apps = Apps::single(new AppEntry(__DIR__ . '/fixtures/boot/app.php'));

/** @return array{pid: string, marker: string} */
$files = static function (string $case): array {
    $pid = tempnam(sys_get_temp_dir(), "ripht_process_natives_{$case}_pid_");
    $marker = tempnam(sys_get_temp_dir(), "ripht_process_natives_{$case}_marker_");
    if ($pid === false || $marker === false) {
        fwrite(STDERR, "could not create temp files\n");
        exit(1);
    }

    return ['pid' => $pid, 'marker' => $marker];
};

$windows = PHP_OS_FAMILY === 'Windows';

/**
 * Windows keeps an exited pid while any handle to the process is open, so "gone" there is
 * the floor's own record: the reap waited on the handle and closed it, leaving nothing to
 * reap, and `tasklist` shows no process under the pid.
 */
$gone = static function (int $pid) use ($windows): bool {
    if ($pid <= 0) {
        return false;
    }
    if ($windows) {
        $listed = (string) shell_exec("tasklist /FI \"PID eq {$pid}\" /FO CSV /NH");

        return ripht_process_reap($pid) === ['ok' => true] && !str_contains($listed, "\"{$pid}\"");
    }

    return posix_kill($pid, 0) === false && posix_get_last_error() === ESRCH_ERRNO;
};

/** 1) cancelled: the 1s deadline fires during the child's 6s sleep. */
['pid' => $pidFile, 'marker' => $markerFile] = $files('cancel');
$cancelled = new Runtime(apps: $apps)->run(static function (Context $c) use ($pidFile, $markerFile): array {
    return $c->withDeadline(1.0)->parallel([
        static fn (Context $x): mixed => $x->runProcess(new MarksShutdown($pidFile, $markerFile, 6.0)),
    ]);
})[0];
$cancelPid = (int) file_get_contents($pidFile);
$cancelMarker = file_get_contents($markerFile);
unlink($pidFile);
unlink($markerFile);

$assert(
    $cancelled instanceof Cancelled && $cancelled->cause === CancelCause::Deadline,
    'the cancelled crossing settles Cancelled(Deadline)',
);
$assert($cancelPid > 0, 'the cancelled child recorded its pid');
$assert($gone($cancelPid), 'the cancelled child is gone from the process table: killed and reaped');
$assert($cancelMarker === '', 'the cancelled child never ran PHP shutdown');

/** 2) successful: the child replies after a short sleep. */
['pid' => $pidFile, 'marker' => $markerFile] = $files('success');
$completed = new Runtime(apps: $apps)->run(
    static fn (Context $c): mixed => $c->runProcess(new MarksShutdown($pidFile, $markerFile, 0.05)),
);
$successPid = (int) file_get_contents($pidFile);
$successMarker = file_get_contents($markerFile);
unlink($pidFile);
unlink($markerFile);

$assert($completed instanceof Completed && $completed->value === 7, 'the successful crossing completes with the far value');
$assert($successPid > 0, 'the successful child recorded its pid');
$assert($gone($successPid), 'the successful child is gone from the process table: reaped');
$assert($successMarker === '', 'the successful child hard-exited without PHP shutdown');

/** 3) the cancel path's kill and reap against a spawn parked on its init frame. */
$forking = new Forking();
$spawn = $forking->run();
$forking->kill($spawn['pid']);
$status = $forking->reap($spawn['pid']);
ripht_fd_close($spawn['handle']);

$assert(
    $status === ($windows ? ['exit' => 1] : ['signal' => SIGKILL]),
    'the killed spawn died by the kill and the reap reports it',
);
$assert($gone($spawn['pid']), 'the killed spawn is gone from the process table');
$assert(ripht_process_kill($spawn['pid']) === ['ok' => true], 'a kill after the reap answers ok');
$assert(ripht_process_reap($spawn['pid']) === ['ok' => true], 'a second reap answers ok with no status');

/** 4) a pid the floor did not spawn: this process, and a pid that names a group. */
$parent = getmypid() ?: 0;
foreach ([$parent, 0, -1] as $pid) {
    foreach (['kill' => ripht_process_kill($pid), 'reap' => ripht_process_reap($pid)] as $native => $answer) {
        $assert(
            ($answer['kind'] ?? null) === 'refused' && ($answer['reason'] ?? null) === 'unknown_process',
            "{$native}({$pid}) is refused unknown_process",
        );
    }
}
$assert($windows || posix_kill($parent, 0), 'this process is still running after the refused kill');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
