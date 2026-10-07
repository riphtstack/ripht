<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Channel\ChannelClosed;
use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\Inbound;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Exception\LogicFault;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Console\Terminal\ResizeEvent;
use Ripht\Console\Theme\Brand;
use Ripht\Contract\Channel;
use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Native\ReactorFault;

/**
 * The {@see Console} a script uses: one duplex session to the `"console"` endpoint, whose Rust handler
 * owns the terminal for the session's lifetime.
 *
 * ```text
 * open     -> Duplex::open(ctx, "console", coalesceLatest)      a capture session: lossless (§5.3)
 *          -> emit config, park on the ready channel       ReadyFrame | refusal | EOF
 * render   -> emit one render body                         the coalescing slot keeps only the latest
 * events   -> the channel the handler's events land in     1024 deep; a full channel closes the session
 * close    -> Duplex::finish()                             the handler restores the tty, then closes
 * ```
 *
 * A session's frame is composed of {@see Region}s. This console is the default region, so a script
 * with one component at a time never sees one; {@see self::region()} adds another, drawn after the
 * ones before it, for a component running alongside. Every render or clear sends the whole composed
 * frame as one body. Key events go to the focused region, resize events to every subscribed one.
 *
 * {@see self::session()} is the bracket a script uses; it also holds echoed output until the terminal
 * is PHP's again. The library never writes the scope's carried value: that slot belongs to the
 * application, so the console reaches `$work` only as its argument.
 */
final class DuplexConsole implements Console
{
    /** How many terminal events may queue before PHP must have read them. */
    public const int EVENT_CAPACITY = 1024;

    /** The longest {@see self::flush()} waits for the handler to take a frame, in seconds. */
    private const float FLUSH_BOUND = 0.5;

    /** The output-buffer chunk size: the handler moves script output into the hold every 64 KiB. */
    private const int OUTPUT_CHUNK = 65536;

    private ?Refusal $refusal = null;

    private bool $overflowed = false;

    private bool $ended = false;

    private ?OutputHold $hold = null;

    private int $emits = 0;

    private int $emittedBytes = 0;

    /** The last body sent, so a composed frame identical to it is not sent again. */
    private ?string $lastBody = null;

    /** How many {@see self::batch()} calls are open; while any is, a change marks the frame dirty. */
    private int $batching = 0;

    /** Whether a region changed inside the open batch, so its end owes one composed frame. */
    private bool $dirty = false;

    /**
     * The frames a capture session drew, in flush order; null on a terminal session.
     *
     * @var Channel<CapturedFrame>|null
     */
    private ?Channel $frames = null;

    /**
     * How many capture controls (press, resize, flush) still await their reply. While any does, the
     * session holds the deterministic clock, so no virtual timer fires between a control and its answer.
     */
    private int $owed = 0;

    /** The default region: what this console's own render, clear and events act on. */
    private readonly Region $main;

    /** @var list<Region> every open region, in frame order, the default first */
    private array $regions;

    /** @var list<Region> the subscribed open regions; the last one has focus */
    private array $focused = [];

    /** @param Channel<TerminalEvent> $events */
    private function __construct(
        private readonly Duplex $duplex,
        Channel $events,
        private readonly Brand $brand,
        private readonly Context $scope,
    ) {
        $this->main = new Region($this, $events);
        $this->regions = [$this->main];
    }

    /**
     * Opens a session and returns once the handler's ready frame has arrived. Throws
     * {@see ConsoleFault::refused()} when the handler refused the session, and
     * {@see ConsoleFault::closed()} when it ended without saying why.
     */
    public static function open(Context $ctx, SessionMode $mode, ?Brand $brand = null): self
    {
        $brand ??= Brand::default();

        return self::start($ctx, Policy::coalesceLatest(), $brand, SessionWire::config($mode, $brand), false);
    }

    /**
     * @internal opens a capture session for {@see Capture}: lossless, so no control frame is coalesced
     * away and every frame reaches the handler in the order it was sent
     */
    public static function capture(Context $ctx, int $columns, int $rows, ?Brand $brand = null): self
    {
        $brand ??= Brand::default();

        return self::start($ctx, Policy::lossless(), $brand, SessionWire::capture($columns, $rows, $brand), true);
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
        self::assertRemovableTopBuffer();
        $depth = ob_get_level();
        $hold = new OutputHold();
        $console = null;
        try {
            flush();
            $console = self::open($ctx, $mode, $brand);
            $console->hold = $hold;
            if (!ob_start($hold->hold(...), self::OUTPUT_CHUNK)) {
                throw LogicFault::outputBuffer('could not be started');
            }
            $result = $work($ctx, $console);
        } catch (\Throwable $fault) {
            try {
                self::cleanup($depth, $console, $hold);
            } catch (\Throwable) {
            }

            throw $fault;
        }
        self::cleanup($depth, $console, $hold);

        return $result;
    }

    /**
     * The events channel. `$ctx` is unused: the channel belongs to the session's scope, which a
     * cancel of `$ctx` releases anyway when `$ctx` is that scope or a descendant.
     *
     * @return Channel<TerminalEvent>
     */
    public function events(Context $ctx): Channel
    {
        return $this->main->events($ctx);
    }

    public function render(Element $element): void
    {
        $this->main->render($element);
    }

    public function clear(): void
    {
        $this->main->clear();
    }

    /**
     * Parks until the pending frame is written to the handler's socket. A bound that runs out, or a
     * channel that ends first, is left for the next render or close to report: the channel stays
     * open on a timeout, and {@see self::guard()} fails once it has ended.
     */
    public function flush(): void
    {
        $this->guard();
        try {
            $this->duplex->flush(self::FLUSH_BOUND);
        } catch (ReactorFault) {
        }
    }

    /**
     * A new region, drawn after every region before it. The caller closes it when its component is
     * done; the session closes whatever is left when it ends.
     */
    public function region(): Region
    {
        $this->guard();
        /** @var Channel<TerminalEvent> $events */
        $events = $this->scope->channel(self::EVENT_CAPACITY);
        $region = new Region($this, $events);
        $this->regions[] = $region;

        return $region;
    }

    /**
     * @internal emits the frame every region composes: the open regions' elements, in order. A
     * body identical to the last one sent is skipped; the handler still shows that frame.
     */
    public function compose(): void
    {
        if ($this->batching > 0) {
            $this->dirty = true;

            return;
        }
        $elements = [];
        foreach ($this->regions as $region) {
            $slot = $region->slot();
            if ($slot !== null) {
                $elements[] = $slot;
            }
        }
        $body = SessionWire::render($elements);
        if ($body === $this->lastBody) {
            return;
        }
        $this->emit($body);
        $this->lastBody = $body;
    }

    /**
     * Runs `$apply` and sends the frame its region changes make, once, when it returns. Renders,
     * clears and closes inside `$apply` only mark the frame changed; a nested batch sends at the
     * outermost end. When `$apply` throws, the changes it made are still sent before the exception
     * reaches the caller, so the terminal never lags the regions.
     *
     * @template T
     * @param callable(): T $apply
     * @return T
     */
    public function batch(callable $apply): mixed
    {
        $this->guard();
        $this->batching++;
        try {
            return $apply();
        } finally {
            $this->batching--;
            if ($this->batching === 0 && $this->dirty) {
                $this->dirty = false;
                if ($this->live()) {
                    $this->compose();
                }
            }
        }
    }

    /** @internal gives `$region` focus: key events go to it until it closes or another subscribes */
    public function focus(Region $region): void
    {
        $this->focused = [...array_values(array_filter($this->focused, static fn (Region $r): bool => $r !== $region)), $region];
    }

    /**
     * @internal drops a closed region from the frame and from focus, which returns to the region
     * that subscribed before it; redraws when the region was showing something
     */
    public function dismiss(Region $region, bool $shown): void
    {
        $keep = static fn (Region $r): bool => $r !== $region;
        $this->regions = array_values(array_filter($this->regions, $keep));
        $this->focused = array_values(array_filter($this->focused, $keep));
        if ($shown && $this->live()) {
            $this->compose();
        }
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
        if ($this->frames !== null) {
            /* The handler owes the close; an in-flight reply must not release its clock hold. */
            $this->owed = 0;
            $this->duplex->holdTime(true);
        }
        try {
            $this->duplex->finish();
            /* A capture session reports a broken channel instead of closing quietly. */
            $cause = $this->frames === null ? null : $this->duplex->closedBy();
            if ($cause !== null) {
                throw ConsoleFault::broken($cause);
            }
        } finally {
            $this->ended = true;
        }
    }

    /** @internal a capture control is about to be sent: hold the clock until its answer arrives */
    public function owe(): void
    {
        $this->owed++;
        $this->duplex->holdTime(true);
    }

    /** @internal sends one capture-mode control body, in order after every frame sent before it */
    public function control(string $body): void
    {
        $this->guard();
        $this->send($body);
    }

    /**
     * @internal the frames a capture session drew, for {@see Capture}
     *
     * @return Channel<CapturedFrame>
     */
    public function frames(): Channel
    {
        return $this->frames ?? throw LogicFault::captureOnly();
    }

    /**
     * @internal fails a console call once the session can no longer serve it. The two overflows
     * come first because each of them also ends the session.
     */
    public function guard(): void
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
        $cause = $this->frames === null ? null : $this->duplex->closedBy();
        if ($cause !== null) {
            throw ConsoleFault::broken($cause);
        }
        if ($this->ended) {
            throw ConsoleFault::closed();
        }
    }

    private static function start(Context $ctx, Policy $policy, Brand $brand, string $config, bool $capturing): self
    {
        $duplex = Duplex::open($ctx, 'console', $policy);
        $ready = $ctx->channel(1);
        /** @var Channel<TerminalEvent> $events */
        $events = $ctx->channel(self::EVENT_CAPACITY);
        $console = new self($duplex, $events, $brand, $ctx);
        if ($capturing) {
            /** @var Channel<CapturedFrame> $frames */
            $frames = $ctx->channel(self::EVENT_CAPACITY);
            $console->frames = $frames;
        }
        $protocol = new SessionProtocol();

        $duplex->onEvent(static function (string $frame) use ($console, $protocol, $ready): void {
            $console->accept($protocol->receive($frame), $ready);
        });
        $duplex->onClose(static function () use ($console, $ready): void {
            $console->ended = true;
            $ready->close();
            $console->frames?->close();
            foreach ($console->regions as $region) {
                $region->end();
            }
        });

        try {
            $duplex->emit($config);
            $ready->receive();
        } catch (ChannelClosed) {
            self::restoreAfterSetupFailure($duplex);

            throw $console->refusal !== null ? ConsoleFault::refused($console->refusal) : ConsoleFault::closed();
        } catch (\Throwable $fault) {
            self::restoreAfterSetupFailure($duplex);

            throw $fault;
        }
        if ($capturing) {
            /* Nothing is owed until the first control, so the deterministic clock may move. */
            $duplex->holdTime(false);
        }

        return $console;
    }

    private static function restoreAfterSetupFailure(Duplex $duplex): void
    {
        try {
            $duplex->finish();

            return;
        } catch (\Throwable) {
        }
        try {
            $duplex->close();
        } catch (\Throwable) {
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
            $status = ob_get_status();
            $flags = $status['flags'] ?? null;
            if (!is_int($flags) || ($flags & PHP_OUTPUT_HANDLER_REMOVABLE) === 0) {
                throw LogicFault::outputBuffer('is not removable');
            }
            if (!ob_end_flush()) {
                throw LogicFault::outputBuffer('could not be released');
            }
        }
    }

    private static function assertRemovableTopBuffer(): void
    {
        if (ob_get_level() === 0) {
            return;
        }
        $status = ob_get_status();
        $flags = $status['flags'] ?? null;
        if (!is_int($flags) || ($flags & PHP_OUTPUT_HANDLER_REMOVABLE) === 0) {
            throw LogicFault::outputBuffer('at the top of the stack is not removable');
        }
    }

    private static function cleanup(int $depth, ?self $console, OutputHold $hold): void
    {
        self::cleanupSteps(
            static function () use ($depth): void {
                self::release($depth);
            },
            static function () use ($console): void {
                $console?->close();
            },
            static function () use ($hold): void {
                self::replay($hold);
            },
        );
    }

    private static function cleanupSteps(\Closure ...$steps): void
    {
        $fault = null;
        foreach ($steps as $step) {
            try {
                $step();
            } catch (\Throwable $caught) {
                $fault ??= $caught;
            }
        }
        if ($fault !== null) {
            throw $fault;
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

    private function emit(string $body): void
    {
        $this->emits++;
        $this->emittedBytes += strlen($body);
        $this->send($body);
    }

    /**
     * Hands one body to the duplex. The session can end between a caller's guard and this send (the
     * handler refused, or the events channel filled while an emit was parked); the duplex then refuses
     * the emit, and the caller gets the session's own fault instead.
     */
    private function send(string $body): void
    {
        try {
            $this->duplex->emit($body);
        } catch (\LogicException) {
            $this->guard();

            throw ConsoleFault::closed();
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
        if ($inbound instanceof EventFrame && !$this->route($inbound->event)) {
            $this->overflowed = true;
            $this->duplex->close();

            return;
        }
        if ($inbound instanceof CapturedFrame && !($this->frames?->offer($inbound) ?? false)) {
            $this->overflowed = true;
            $this->duplex->close();

            return;
        }
        $answered = $inbound instanceof EventFrame
            && ($inbound->event instanceof KeyEvent || $inbound->event instanceof ResizeEvent)
            && $inbound->event->seq !== null;
        $answers = $answered || $inbound instanceof CapturedFrame;
        if ($answers && $this->owed > 0) {
            /* Deliver first so the waiter is runnable before the clock moves. */
            $this->owed--;
            if ($this->owed === 0) {
                $this->duplex->holdTime(false);
            }
        }
    }

    /** Whether the session can still send: not ended, refused, or overflowed. */
    private function live(): bool
    {
        return !$this->ended && $this->refusal === null && !$this->overflowed;
    }

    /**
     * Delivers one event: a resize to every subscribed region and the default one, anything else to
     * the focused region, or the default one when none has subscribed. False when a channel is full.
     */
    private function route(TerminalEvent $event): bool
    {
        if ($event instanceof ResizeEvent) {
            $delivered = true;
            foreach ($this->regions as $region) {
                if ($region === $this->main || $region->subscribed()) {
                    $delivered = $region->offer($event) && $delivered;
                }
            }

            return $delivered;
        }

        $target = $this->focused === [] ? $this->main : $this->focused[count($this->focused) - 1];

        return $target->offer($event);
    }
}
