<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Native\Offload as NativeOffload;
use Ripht\Native\ReactorFault;
use Ripht\Offload\JobFailed;
use Ripht\Runtime\Scheduler;

/**
 * Named Rust offload jobs. `Offload::call($job, $input)` runs a job the host registered on the
 * floor's thread pool, OFF the carrier thread, and PARKS the fiber until its reply — the
 * scheduler keeps serving other fibers and timers meanwhile. Straight-line, no await.
 *
 * The job set is host policy: a host registers jobs by name in Rust, and PHP passes bytes in and
 * gets bytes back. Unlike {@see Cpu::burn}, which runs a fixed built-in loop, the work is whatever
 * the named job does. Off-carrier PHP work is `Context::runProcess`.
 *
 * Outcomes: the reply bytes; {@see JobFailed} when the job returned an error; a
 * {@see ReactorFault} when the job panicked (`offload: job_panicked`), the name is not registered,
 * or the reply is missing. A cancelled caller closes its handle; the job runs to its end and its
 * result is discarded.
 */
final class Offload
{
    /** The most bytes one read takes, matching the floor's per-read cap. */
    private const int READ_CAP = 1048576;

    private const string STATUS_OK = "\x00";

    private const string STATUS_FAILED = "\x01";

    private const string STATUS_PANICKED = "\x02";

    private static ?NativeOffload $native = null;

    /**
     * Run `$job` with `$input` and return its reply.
     *
     * @throws JobFailed when the job returned an error
     * @throws ReactorFault when the job panicked, is not registered, or sent no reply
     */
    public static function call(string $job, string $input): string
    {
        $scheduler = Scheduler::current();
        $handle = (self::$native ??= new NativeOffload())->call($job, $input);
        $chunks = [];
        try {
            do {
                $scheduler->parkOnReadable($handle);
                $chunk = $scheduler->fdRead($handle, self::READ_CAP);
                $chunks[] = $chunk;
            } while ($chunk !== '');
        } finally {
            $scheduler->closeHandle($handle);
        }
        $reply = implode('', $chunks);

        return match ($reply === '' ? null : $reply[0]) {
            self::STATUS_OK => substr($reply, 1),
            self::STATUS_FAILED => throw JobFailed::withMessage($job, substr($reply, 1)),
            self::STATUS_PANICKED => throw ReactorFault::refused('offload', 'job_panicked'),
            null => throw ReactorFault::refused('offload', 'no_reply'),
            default => throw ReactorFault::refused('offload', 'malformed_reply'),
        };
    }
}
