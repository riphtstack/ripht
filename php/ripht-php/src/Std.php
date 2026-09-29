<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Native\Std as NativeStd;

/**
 * The process standard streams as opaque reactor handles, so `Io::read` /
 * `Io::write` / `Io::writeAll` work over stdin, stdout, and stderr exactly as they
 * do over a socket pair — non-blocking, backpressured, and parking the fiber rather
 * than blocking the carrier thread.
 *
 * Each stream is DUPed once per process and its handle MEMOIZED: repeated calls to
 * {@see in}/{@see out}/{@see err} return the SAME handle, never a fresh dup (which
 * would leak one descriptor per call). Memoization is process-scoped static state; a
 * `runProcess` child is a fresh process with a fresh statics table, so it dups its
 * own std fds independently — no handle crosses the fork.
 *
 * BINDING NOTE — the dup always targets the PROCESS fd 0/1/2, and each host makes
 * those the right descriptors. A serve worker puts framed responses on a private
 * duplicate of its inherited stdout and `dup2`s the host's private application-stdout
 * fd onto fd 1, so `out()` binds application stdout and never the v7 framed transport
 * (sharing that fd would interleave app bytes into response frames). See CONTRACT.md
 * § std streaming.
 */
final class Std
{
    private const int STDIN = 0;
    private const int STDOUT = 1;
    private const int STDERR = 2;

    /** @var array<int, int> memoized `which` => opaque reactor handle (dup once per stream) */
    private static array $handles = [];

    private static ?NativeStd $native = null;

    /** The opaque reactor handle over stdin (fd 0). */
    public static function in(): int
    {
        return self::handle(self::STDIN);
    }

    /** The opaque reactor handle over stdout (fd 1). */
    public static function out(): int
    {
        return self::handle(self::STDOUT);
    }

    /** The opaque reactor handle over stderr (fd 2). */
    public static function err(): int
    {
        return self::handle(self::STDERR);
    }

    private static function handle(int $which): int
    {
        return self::$handles[$which] ??= (self::$native ??= new NativeStd())->stream($which);
    }
}
