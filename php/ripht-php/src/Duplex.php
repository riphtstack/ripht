<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Contract\Context;
use Ripht\Duplex\Outbound;
use Ripht\Duplex\Policy;
use Ripht\Native\Duplex as NativeDuplex;
use Ripht\Native\ReactorFault;
use Ripht\Runtime\Frame;
use Ripht\Runtime\Scheduler;

/**
 * A PERSISTENT bidirectional PHP<->Rust channel over ONE reactor handle to a NAMED Rust
 * endpoint. TWO INDEPENDENT framed streams are multiplexed on that handle — outbound
 * commands and inbound events — and it is NOT request/reply: a command has no paired
 * reply, and events arrive unsolicited. Built on the SINGLE-OWNER-LOOP: exactly ONE
 * spawned fiber owns the handle and does all reading and writing. Two fibers cannot
 * share it — the reactor's `arm` is last-arm-wins (non-additive) and a park is one
 * waiter per handle — so the one loop parks ONCE per turn with a combined interest
 * ({@see Scheduler::parkDuplex}) and services whichever side readied.
 *
 * NO HEAD-OF-LINE BLOCKING: the loop's readable branch runs independently of its
 * writable branch within a wake, and the writable branch drains without ever blocking
 * (a conditional, one-step non-blocking write) — so a full outbound never delays inbound
 * delivery. DYNAMIC WRITABLE ARMING: readable is always armed, writable ONLY when there
 * is pending outbound, so a perpetually-writable idle socket does not busy-wake under
 * level-triggering; {@see emit} nudges a parked idle loop to re-arm writable.
 *
 * ASYMMETRIC BACKPRESSURE ({@see Policy}): OUTBOUND is coalesce-latest (one slot, drop
 * stale, non-blocking) OR lossless (bounded FIFO, `emit` parks when full); INBOUND is
 * ALWAYS lossless-bounded — an event is never coalesced or dropped, the source is
 * backpressured instead (the handler runs inline in the loop, so while it runs the loop
 * is not reading and the socket buffer fills back to the endpoint).
 *
 * OBSERVABLE RAII: {@see close} stops the loop, closes the handle (the endpoint's handler
 * sees EOF and runs its own cleanup), and fires the registered close hook — consumer policy
 * ripht never interprets. Far-side restore belongs to the endpoint handler, on its own thread.
 *
 * GRACEFUL HALF-CLOSE: {@see finish} refuses further emits, lets the loop drain every
 * accepted outbound frame, half-closes the write side (the endpoint reads EOF), and keeps
 * delivering inbound until the endpoint closes its end; that EOF tears the channel down.
 * The caller parks for the whole exchange, bounded by a timeout and by its own scope.
 */
final class Duplex
{
    private const int CHUNK = 65536;

    private bool $closing = false;

    private bool $torndown = false;

    /** {@see finish} was called: emits refuse, and the loop half-closes once outbound drains. */
    private bool $finishing = false;

    /** The write side is shut; the loop only reads until the endpoint's EOF. */
    private bool $halfClosed = false;

    /** The finish bound elapsed before the endpoint's EOF. */
    private bool $finishExpired = false;

    /** The half-close refusal that ended a {@see finish}, rethrown to its caller. */
    private ?ReactorFault $finishFault = null;

    /** @var ?\Fiber<mixed, mixed, mixed, mixed> the {@see finish} caller parked until teardown */
    private ?\Fiber $finishWaiter = null;

    /** The scope of the finish bound's timer fiber, cancelled by teardown so it never lingers. */
    private ?Context $finishTimer = null;

    /** The loop's own supervised context — {@see close} cancels it to release the park. */
    private ?Context $loopContext = null;

    /** The still-unwritten tail of the outbound frame currently being drained. */
    private string $outFragment = '';

    /** COALESCE_LATEST: the single pending command body, replaced on each emit (drop stale). */
    private ?string $pendingSlot = null;

    /** @var list<string> LOSSLESS: the bounded outbound FIFO of command bodies */
    private array $outQueue = [];

    /** @var list<\Fiber<mixed, mixed, mixed, mixed>> LOSSLESS: emitters parked on a full FIFO */
    private array $outWaiters = [];

    /** The inbound partial-frame accumulator, parsed one complete frame at a time. */
    private string $inBuffer = '';

    /** @var ?\Closure(string): void the inbound event consumer (lossless, ordered, inline) */
    private ?\Closure $handler = null;

    /** @var list<string> inbound frames received before a handler was attached (bounded, never dropped) */
    private array $pendingIn = [];

    /** @var ?\Closure(): void the observable close hook (finally-restore) */
    private ?\Closure $closeHook = null;

    private int $wakes = 0;

    private int $inboundWhilePending = 0;

    private function __construct(
        private readonly Scheduler $scheduler,
        private readonly int $handle,
        private readonly Policy $policy,
        private readonly Context $owner,
    ) {}

    /**
     * Open a persistent duplex channel to the NAMED endpoint under `$policy`, and spawn
     * the single-owner loop as a fiber bound to `$context` (so the channel cannot outlive
     * its scope, and a scope cancel tears it down). Register a consumer with {@see onEvent}
     * BEFORE the scheduler next runs the loop so no inbound event is buffered ahead of it.
     */
    public static function open(Context $context, string $endpoint, Policy $policy): self
    {
        $scheduler = Scheduler::current();
        $handle = new NativeDuplex()->open($endpoint);
        $duplex = new self($scheduler, $handle, $policy, $context);
        $context->spawn(function (Context $loopContext) use ($duplex): void {
            $duplex->run($loopContext);
        });

        return $duplex;
    }

    /**
     * Register the inbound event consumer, flushing any events buffered before now.
     *
     * The handler runs inline in the single-owner loop, so a throw escapes the loop and tears
     * the whole duplex down (both streams, the handle, the endpoint's EOF). A consumer that
     * must survive a bad frame recovers inside its own handler; only unrecoverable state
     * should escape.
     */
    public function onEvent(\Closure $handler): void
    {
        $this->handler = $handler;
        foreach ($this->pendingIn as $frame) {
            $handler($frame);
        }
        $this->pendingIn = [];
    }

    /** Register the observable close hook (the finally-restore fired by {@see close}). */
    public function onClose(\Closure $restore): void
    {
        $this->closeHook = $restore;
    }

    /**
     * Enqueue an outbound command. COALESCE_LATEST replaces the single pending slot (drop
     * stale, non-blocking); LOSSLESS appends to the bounded FIFO and PARKS the caller when
     * it is full (backpressure). Either way it nudges a parked idle loop to re-arm writable
     * so the new pending is drained without waiting for an inbound event.
     */
    public function emit(string $commandBody): void
    {
        $this->refuseEmitWhenEnded();

        if ($this->policy->outbound === Outbound::CoalesceLatest) {
            $this->pendingSlot = $commandBody;
            $this->scheduler->armDuplexWritable($this->handle);

            return;
        }

        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('Duplex::emit (lossless) must run inside a scheduled fiber');
        while (!$this->isClosing() && !$this->isFinishing() && count($this->outQueue) >= $this->policy->outboundCapacity) {
            $this->outWaiters[] = $fiber;
            $this->scheduler->parkBlocked(function () use ($fiber): void {
                $this->outWaiters = array_values(array_filter(
                    $this->outWaiters,
                    static fn (\Fiber $waiter): bool => $waiter !== $fiber,
                ));
            });
        }
        $this->refuseEmitWhenEnded();
        $this->outQueue[] = $commandBody;
        $this->scheduler->armDuplexWritable($this->handle);
    }

    /**
     * Whether close has been requested. Read through a method — never the property
     * directly — everywhere it is re-checked after a park: another fiber's {@see close}
     * flips it while this fiber is suspended inside `parkBlocked`, a mutation the analyzer
     * cannot see through a property narrowed by an earlier guard.
     */
    private function isClosing(): bool
    {
        return $this->closing;
    }

    /** Whether {@see finish} was called; read through a method for the same reason as {@see isClosing}. */
    private function isFinishing(): bool
    {
        return $this->finishing;
    }

    /** Whether teardown has run; read through a method for the same reason as {@see isClosing}. */
    private function isTornDown(): bool
    {
        return $this->torndown;
    }

    private function refuseEmitWhenEnded(): void
    {
        if ($this->isClosing()) {
            throw new \LogicException('Duplex::emit on a closed channel');
        }
        if ($this->isFinishing()) {
            throw new \LogicException('Duplex::emit after finish');
        }
    }

    /**
     * Stop the loop and tear the channel down. Cancels the loop's context so a parked
     * loop releases at once; teardown (closing the handle, firing the close hook) runs in
     * the loop's `finally`. Idempotent.
     */
    public function close(): void
    {
        if ($this->closing) {
            return;
        }
        $this->closing = true;
        $this->loopContext?->cancel();
    }

    /**
     * Close gracefully and wait for the endpoint to finish. Every outbound frame already
     * accepted is written, then the write side is half-closed so the endpoint reads EOF;
     * inbound keeps flowing to the handler until the endpoint closes its end, and that
     * EOF tears the channel down (the close hook fires once). The caller PARKS until the
     * teardown; it never polls.
     *
     * A later {@see emit} throws `LogicException`, and a lossless emitter parked on a full
     * FIFO wakes and throws the same way: its frame was never accepted. The wait is bounded
     * by `$timeoutSeconds`: when the endpoint has not closed by then the channel is closed
     * and `ReactorFault('duplex_finish_timeout')` is thrown. A cancel or deadline on the
     * caller's scope wakes it at once, closes the channel, and propagates. A refused
     * half-close closes the channel and is rethrown as its `ReactorFault`. On a channel
     * that is already closed, closing, or torn down it returns immediately.
     */
    public function finish(float $timeoutSeconds = 2.0): void
    {
        if ($this->closing || $this->torndown) {
            return;
        }
        if ($this->finishing) {
            throw new \LogicException('Duplex::finish is already waiting on this channel');
        }
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('Duplex::finish must run inside a scheduled fiber');

        $this->finishing = true;
        $this->finishWaiter = $fiber;
        $this->releaseOutboundWaiters();
        $this->startFinishBound($timeoutSeconds);
        $this->scheduler->armDuplexWritable($this->handle);

        try {
            $this->scheduler->parkBlocked(function (): void {
                $this->finishWaiter = null;
            });
        } catch (\Throwable $wake) {
            $this->finishWaiter = null;
            $this->close();

            throw $wake;
        }

        if ($this->finishFault !== null) {
            throw $this->finishFault;
        }
        if ($this->finishExpired) {
            throw new ReactorFault('duplex_finish_timeout');
        }
    }

    /**
     * Spawn the finish bound on the owning scope: a timer fiber that, when the channel is
     * still up at expiry, marks the bound expired and closes the channel. Teardown cancels
     * its scope, so a finish that completes in time leaves no fiber holding that scope open.
     */
    private function startFinishBound(float $timeoutSeconds): void
    {
        $timeoutNs = (int) (max(0.0, $timeoutSeconds) * 1_000_000_000);
        $this->owner->spawn(function (Context $timer) use ($timeoutNs): void {
            if ($this->torndown) {
                return;
            }
            $this->finishTimer = $timer;
            $this->scheduler->parkOnTimer($timeoutNs);
            if ($this->isTornDown() || $this->isClosing()) {
                return;
            }
            $this->finishExpired = true;
            $this->close();
        });
    }

    /** How many times the loop woke — flat over an idle interval proves it parks, not spins. */
    public function wakeCount(): int
    {
        return $this->wakes;
    }

    /** Inbound events delivered WHILE outbound had pending — {@see close} to zero proves no-HOL. */
    public function inboundWhileOutboundPending(): int
    {
        return $this->inboundWhilePending;
    }

    /**
     * The single-owner loop body. Runs under `$loopContext` (captured for {@see close}),
     * parks ONCE per turn on the combined interest, and services each side that readied.
     * The `finally` guarantees teardown on every exit path — a clean close, a context
     * cancel (a thrown `CancelSignal`), an endpoint EOF, or a frame fault.
     */
    private function run(Context $loopContext): void
    {
        $this->loopContext = $loopContext;
        try {
            while (!$this->closing) {
                $this->halfCloseWhenDrained();
                if ($this->isClosing()) {
                    break;
                }
                $readiness = $this->scheduler->parkDuplex($this->handle, $this->hasPendingOut());
                $this->wakes++;
                if ($readiness['readable']) {
                    $this->drainInbound();
                }
                if (!$this->closing && $readiness['writable']) {
                    $this->drainOutboundStep();
                }
            }
        } finally {
            $this->teardown();
        }
    }

    /**
     * Once finishing and every accepted outbound frame is written, shut the write side —
     * exactly once. The endpoint reads EOF; this side keeps reading until the endpoint's
     * own EOF ends the loop. A refused half-close closes the channel and is rethrown by
     * {@see finish}.
     */
    private function halfCloseWhenDrained(): void
    {
        if (!$this->finishing || $this->halfClosed || $this->hasPendingOut()) {
            return;
        }
        $this->halfClosed = true;
        try {
            $this->scheduler->fdShutdownWrite($this->handle);
        } catch (ReactorFault $refused) {
            $this->finishFault = $refused;
            $this->closing = true;
        }
    }

    /** Read one chunk, deliver every complete inbound frame in it (never coalesced/dropped). */
    private function drainInbound(): void
    {
        $chunk = $this->scheduler->fdRead($this->handle, self::CHUNK);
        if ($chunk === '') {
            $this->closing = true;

            return;
        }
        $this->inBuffer .= $chunk;
        while (($frame = Frame::tryTake($this->inBuffer)) !== null) {
            $this->deliverInbound($frame);
        }
    }

    /**
     * Deliver one inbound event: inline to the handler when set (lossless, ordered — while
     * it runs the loop is not reading, which backpressures the endpoint), else buffer up to
     * the inbound capacity. Overflowing the pre-handler buffer is a {@see ReactorFault}
     * (a duplex opened but never consumed), never a silent drop.
     */
    private function deliverInbound(string $frame): void
    {
        if ($this->hasPendingOut()) {
            $this->inboundWhilePending++;
        }
        if ($this->handler !== null) {
            ($this->handler)($frame);

            return;
        }
        if (count($this->pendingIn) >= $this->policy->inboundCapacity) {
            throw new ReactorFault('inbound_overflow');
        }
        $this->pendingIn[] = $frame;
    }

    /**
     * One non-blocking outbound step: top up the current fragment from the next queued
     * frame when empty, then write once. A partial write leaves the remainder for the next
     * writable wake — it NEVER loops to completion here, so a full socket cannot block the
     * loop and starve inbound (the no-HOL guarantee). Writing only after a writable
     * readiness (the loop armed writable and the poll reported it) avoids an EAGAIN throw.
     */
    private function drainOutboundStep(): void
    {
        if ($this->outFragment === '') {
            $next = $this->takeNextOutbound();
            if ($next === null) {
                return;
            }
            $this->outFragment = Frame::encode($next);
        }
        $written = $this->scheduler->fdWrite($this->handle, $this->outFragment);
        $this->outFragment = substr($this->outFragment, $written);
    }

    /** Pull the next outbound body: the coalesce slot, or one FIFO entry (admitting a parked emitter). */
    private function takeNextOutbound(): ?string
    {
        if ($this->policy->outbound === Outbound::CoalesceLatest) {
            $body = $this->pendingSlot;
            $this->pendingSlot = null;

            return $body;
        }
        if ($this->outQueue === []) {
            return null;
        }
        $body = array_shift($this->outQueue);
        $this->wakeOutboundWaiter();

        return $body;
    }

    private function hasPendingOut(): bool
    {
        if ($this->outFragment !== '') {
            return true;
        }

        return $this->policy->outbound === Outbound::CoalesceLatest
            ? $this->pendingSlot !== null
            : $this->outQueue !== [];
    }

    /** Wake every emitter parked on a full FIFO; each re-checks the channel state on resume. */
    private function releaseOutboundWaiters(): void
    {
        foreach ($this->outWaiters as $waiter) {
            $this->scheduler->resumeBlocked($waiter, null);
        }
        $this->outWaiters = [];
    }

    /** Admit one emitter parked on a full FIFO after a slot frees (backpressure release). */
    private function wakeOutboundWaiter(): void
    {
        if ($this->outWaiters === []) {
            return;
        }
        $fiber = array_shift($this->outWaiters);
        $this->scheduler->resumeBlocked($fiber, null);
    }

    /**
     * Close the handle (the endpoint sees EOF and runs its cleanup), release any parked
     * emitter and the {@see finish} caller so a close never hangs a fiber, cancel the
     * finish bound's timer, and fire the observable close hook. Runs exactly once, from
     * the loop's `finally`.
     */
    private function teardown(): void
    {
        if ($this->torndown) {
            return;
        }
        $this->torndown = true;
        $this->releaseOutboundWaiters();
        if ($this->finishWaiter !== null) {
            $this->scheduler->resumeBlocked($this->finishWaiter, null);
            $this->finishWaiter = null;
        }
        $this->finishTimer?->cancel();
        $this->scheduler->closeHandle($this->handle);
        if ($this->closeHook !== null) {
            ($this->closeHook)();
        }
    }
}
