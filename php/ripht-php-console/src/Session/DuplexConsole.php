<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Channel\ChannelClosed;
use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Inbound;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Theme\Brand;
use Ripht\Contract\Channel;
use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;

/**
 * The {@see Console} a script uses: one duplex session to the `"console"` endpoint, whose Rust handler
 * owns the terminal for the session's lifetime.
 *
 * ```text
 * open     -> Duplex::open(ctx, "console", coalesceLatest)
 *          -> emit config, park on the ready channel       ReadyFrame | refusal | EOF
 * render   -> emit one render body                         the coalescing slot keeps only the latest
 * events   -> the channel the handler's events land in     1024 deep; a full channel closes the session
 * close    -> Duplex::close()                              the handler sees EOF and restores the tty
 * ```
 *
 * {@see self::session()} is the bracket a script uses; it also holds echoed output until the terminal
 * is PHP's again. The library never writes the scope's carried value: that slot belongs to the
 * application, so the console reaches `$work` only as its argument.
 */
final class DuplexConsole implements Console
{
    /** How many terminal events may queue before PHP must have read them. */
    public const int EVENT_CAPACITY = 1024;

    /** The output-buffer chunk size: the handler moves script output into the hold every 64 KiB. */
    private const int OUTPUT_CHUNK = 65536;

    private ?Refusal $refusal = null;

    private bool $overflowed = false;

    private bool $ended = false;

    private ?OutputHold $hold = null;

    private int $emits = 0;

    private int $emittedBytes = 0;

    /** @param Channel<TerminalEvent> $events */
    private function __construct(
        private readonly Duplex $duplex,
        private readonly Channel $events,
        private readonly Brand $brand,
    ) {}

    /**
     * Opens a session and returns once the handler's ready frame has arrived. Throws
     * {@see ConsoleFault::refused()} when the handler refused the session, and
     * {@see ConsoleFault::closed()} when it ended without saying why.
     */
    public static function open(Context $ctx, SessionMode $mode, ?Brand $brand = null): self
    {
        $duplex = Duplex::open($ctx, 'console', Policy::coalesceLatest());
        $ready = $ctx->channel(1);
        /** @var Channel<TerminalEvent> $events */
        $events = $ctx->channel(self::EVENT_CAPACITY);
        $console = new self($duplex, $events, $brand ?? Brand::default());
        $protocol = new SessionProtocol();

        $duplex->onEvent(static function (string $frame) use ($console, $protocol, $ready): void {
            $console->accept($protocol->receive($frame), $ready);
        });
        $duplex->onClose(static function () use ($console, $ready, $events): void {
            $console->ended = true;
            $ready->close();
            $events->close();
        });

        $duplex->emit(SessionWire::config($mode, $console->brand));
        try {
            $ready->receive();
        } catch (ChannelClosed) {
            $duplex->close();

            throw $console->refusal !== null ? ConsoleFault::refused($console->refusal) : ConsoleFault::closed();
        }

        return $console;
    }

    /**
     * Runs `$work` inside an open session and closes it on every exit path.
     *
     * The script's output is held for the whole bracket: pending SAPI output is flushed first, while the
     * terminal is still PHP's; everything echoed afterwards goes into an {@see OutputHold}; and the held
     * bytes are written after the session closes, followed by one line counting any bytes dropped past
     * the hold's capacity. `$ctx` reaches `$work` unchanged; the scope's carried value is never written.
     *
     * @template T
     * @param callable(Context, Console): T $work
     * @return T
     */
    public static function session(Context $ctx, SessionMode $mode, ?Brand $brand, callable $work): mixed
    {
        flush();
        $console = self::open($ctx, $mode, $brand);
        $hold = new OutputHold();
        $console->hold = $hold;
        $depth = ob_get_level();
        ob_start($hold->hold(...), self::OUTPUT_CHUNK);

        $completed = false;
        try {
            $result = $work($ctx, $console);
            $completed = true;

            return $result;
        } finally {
            self::release($depth);
            self::end($console, $hold, $completed);
        }
    }

    /**
     * Closes the session, then writes the held output onto the restored terminal. A failure to close
     * surfaces only when `$work` completed: when `$work` threw, its exception is the one the caller
     * gets, and the close failure is dropped rather than replacing it.
     */
    private static function end(self $console, OutputHold $hold, bool $completed): void
    {
        try {
            $console->close();
        } catch (\Throwable $fault) {
            self::replay($hold);
            if ($completed) {
                throw $fault;
            }

            return;
        }

        self::replay($hold);
    }

    /**
     * The events channel. `$ctx` is unused: the channel belongs to the session's scope, which a
     * cancel of `$ctx` releases anyway when `$ctx` is that scope or a descendant.
     *
     * @return Channel<TerminalEvent>
     */
    public function events(Context $ctx): Channel
    {
        $this->guard();

        return $this->events;
    }

    public function render(Element $element): void
    {
        $this->guard();
        $this->emit(SessionWire::render([$element]));
    }

    public function clear(): void
    {
        $this->guard();
        $this->emit(SessionWire::render([]));
    }

    /**
     * How many frames this session has handed to the duplex.
     *
     * @internal a measurement counter, not part of the console surface
     */
    public function emits(): int
    {
        return $this->emits;
    }

    /**
     * The total body bytes of those frames.
     *
     * @internal a measurement counter, not part of the console surface
     */
    public function emittedBytes(): int
    {
        return $this->emittedBytes;
    }

    /**
     * How many times the duplex loop woke; see {@see Duplex::wakeCount()}.
     *
     * @internal a measurement counter, not part of the console surface
     */
    public function wakes(): int
    {
        return $this->duplex->wakeCount();
    }

    private function emit(string $body): void
    {
        $this->emits++;
        $this->emittedBytes += strlen($body);
        $this->duplex->emit($body);
    }

    public function brand(): Brand
    {
        return $this->brand;
    }

    /**
     * Ends the session and returns once the terminal is restored; idempotent.
     *
     * `Duplex::finish()` sends the last pending render, half-closes, and parks until the handler closes
     * its end — which it does only after leaving the alternate screen and restoring the terminal's modes.
     * Output written after this returns lands on the restored terminal. When the handler doesn't close
     * within the bound, the channel is closed and `ReactorFault('duplex_finish_timeout')` is thrown.
     */
    public function close(): void
    {
        try {
            $this->duplex->finish();
        } finally {
            $this->ended = true;
        }
    }

    /**
     * Applies one classified frame. Runs inline in the duplex loop, where a throw tears the duplex down,
     * so nothing here throws: a bad frame was already counted by the protocol, and a full event channel
     * closes the session instead of dropping an event.
     *
     * @param Channel<mixed> $ready
     */
    private function accept(Inbound $inbound, Channel $ready): void
    {
        if ($inbound instanceof ReadyFrame) {
            $ready->offer(true);

            return;
        }
        if ($inbound instanceof RefusedFrame) {
            $this->refusal = $inbound->refusal;
            $ready->close();

            return;
        }
        if ($inbound instanceof EventFrame && !$this->events->offer($inbound->event)) {
            $this->overflowed = true;
            $this->duplex->close();
        }
    }

    /**
     * Fails a console call once the session can no longer serve it. The two overflows come first
     * because each of them also ends the session.
     */
    private function guard(): void
    {
        if ($this->overflowed) {
            throw ConsoleFault::overflow();
        }
        if ($this->hold !== null && $this->hold->overflowed()) {
            throw ConsoleFault::outputOverflow($this->hold->dropped());
        }
        if ($this->refusal !== null) {
            throw ConsoleFault::refused($this->refusal);
        }
        if ($this->ended) {
            throw ConsoleFault::closed();
        }
    }

    /**
     * Pops every output buffer above `$depth`: the session's own, plus any `$work` left open.
     * `ob_end_flush()` runs the hold's handler over the tail still below the chunk size, so the last
     * partial chunk is held too, and the handler returns `''`, so none of it reaches the terminal.
     * An inner buffer's content flushes into the session's buffer and is held the same way.
     */
    private static function release(int $depth): void
    {
        while (ob_get_level() > $depth) {
            ob_end_flush();
        }
    }

    /** Writes the held output to the terminal, now PHP's again, then reports any bytes dropped. */
    private static function replay(OutputHold $hold): void
    {
        echo $hold->held();

        $dropped = $hold->dropped();
        if ($dropped > 0) {
            echo "[ripht-console: {$dropped} bytes of output were dropped while a console session was open]\n";
        }
    }
}
