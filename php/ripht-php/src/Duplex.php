<?php

declare(strict_types=1);

namespace Ripht;

use Ripht\Contract\Context;
use Ripht\Duplex\EmitOnClosed;
use Ripht\Duplex\Outbound;
use Ripht\Duplex\Policy;
use Ripht\Native\Duplex as NativeDuplex;
use Ripht\Native\ReactorFault;
use Ripht\Runtime\CancelSignal;
use Ripht\Runtime\Context as RuntimeContext;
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
 * The caller parks for the whole exchange, bounded by a timeout.
 *
 * WRITTEN BEFORE CONTINUING: {@see flush} parks the caller until every accepted outbound
 * byte is on the socket, so synchronous work that follows never delays a frame emitted
 * before it. The channel stays open; the wait is bounded by a timeout.
 *
 * CANCELLATION CLOSES GRACEFULLY: a cancel or deadline that reaches the loop's scope or a
 * {@see finish} caller's scope drops pending outbound, half-closes, and keeps delivering
 * inbound until the endpoint's EOF — under a detached scope no ancestor's cancel reaches,
 * bounded by {@see CANCEL_DRAIN_SECONDS}. The drain runs inside the loop's own frame, so
 * whatever awaits the owning scope awaits the drain too; the loop's frame then settles
 * `Cancelled` with the cancellation that started it.
 */
final class Duplex
{
    private const int CHUNK = 65536;

    /**
     * How long a cancelled channel waits for the endpoint's EOF after its half-close. It
     * covers an endpoint that restores its own state on EOF; one that never closes its end
     * costs the owning scope this much once, and every channel on that scope drains
     * concurrently within the same interval.
     */
    private const float CANCEL_DRAIN_SECONDS = 1.5;

    /**
     * The cancellation that started the drain, or null while none has. Set once; the loop's
     * frame rethrows it after teardown.
     */
    private ?CancelSignal $drainCause = null;

    /**
     * The detached scope the drain runs under: no parent, so no ancestor's cancel reaches
     * it, and a deadline {@see CANCEL_DRAIN_SECONDS} after the drain starts.
     */
    private ?RuntimeContext $shield = null;

    /** @var list<\Fiber<mixed, mixed, mixed, mixed>> fibers parked under the shield until teardown */
    private array $drainWaiters = [];

    private bool $closing = false;

    private bool $torndown = false;

    /** Teardown and its observable close hook have both finished. */
    private bool $teardownComplete = false;

    /** {@see finish} was called: emits refuse, and the loop half-closes once outbound drains. */
    private bool $finishing = false;

    /** The write side is shut; the loop only reads until the endpoint's EOF. */
    private bool $halfClosed = false;

    /** The finish bound elapsed before the endpoint's EOF. */
    private bool $finishExpired = false;

    /** Whether a cancellation's drain discarded accepted outbound before it was written. */
    private bool $outputDropped = false;

    /** The half-close refusal that ended a {@see finish}, rethrown to its caller. */
    private ?ReactorFault $finishFault = null;

    /** @var ?\Fiber<mixed, mixed, mixed, mixed> the {@see finish} caller parked until teardown */
    private ?\Fiber $finishWaiter = null;

    /** The scope of the finish bound's timer fiber, cancelled by teardown so it never lingers. */
    private ?Context $finishTimer = null;

    /** The loop's own supervised context — {@see close} cancels it to release the park. */
    private ?Context $loopContext = null;

    /**
     * The loop's own fiber. It is the only fiber that writes, so a {@see flush} from it — an
     * inbound handler — could never be resumed by a write.
     *
     * @var ?\Fiber<mixed, mixed, mixed, mixed>
     */
    private ?\Fiber $loopFiber = null;

    /** @var array<int, \Fiber<mixed, mixed, mixed, mixed>> {@see flush} callers parked until outbound is written, by flush token */
    private array $flushWaiters = [];

    /** @var array<int, Context> the scope of each waiting flush's bound timer, by flush token */
    private array $flushTimers = [];

    /** The last flush token issued; each {@see flush} call takes the next one. */
    private int $flushTokens = 0;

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

    /** The throwable that ended the loop, or null; read through {@see closedBy}. */
    private ?\Throwable $closedBy = null;

    /** The owner's clock setting through {@see holdTime}; null until it is called. */
    private ?bool $clockChoice = null;

    /** Calls parked on the endpoint ({@see finish}, {@see flush}); while any is, a released channel holds the clock. */
    private int $peerWaits = 0;

    /** @var ?\Closure(): void the observable close hook (finally-restore) */
    private ?\Closure $closeHook = null;

    /** @var ?\Closure(): void the owner's reap hook, withdrawn by {@see teardown} */
    private ?\Closure $reapHook = null;

    private int $wakes = 0;

    private int $inboundWhilePending = 0;

    private function __construct(
        private readonly Scheduler $scheduler,
        private readonly int $handle,
        private readonly Policy $policy,
        private ?Context $owner,
    ) {}

    /**
     * Open a persistent duplex channel to the NAMED endpoint under `$policy`, and spawn
     * the single-owner loop as a fiber bound to `$context` (so the channel cannot outlive
     * its scope, and a scope cancel drains it, then tears it down). Register a consumer with {@see onEvent}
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
        /**
         * A scope cancelled before the loop first runs never starts it, so the loop's
         * teardown never runs. The owner's reap closes the channel then; on every other
         * path teardown has already run and this is a no-op.
         */
        $duplex->reapHook = static function () use ($duplex): void {
            $duplex->teardown();
        };
        $context->onReap($duplex->reapHook);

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

    /**
     * Set whether this channel's parked loop holds the deterministic clock. `false` releases
     * it while the endpoint owes PHP nothing: a deterministic loop with nothing ready and
     * every parked handle released advances to its next timer instead of waiting on this
     * channel. `true` holds it explicitly: the loop waits for input, and when none arrives
     * within the Runtime's held-clock limit the loop resumes with `ReactorFault` and the
     * channel tears down. A channel that never calls this holds the clock with no limit.
     * On a released channel {@see finish} and {@see flush} hold the clock while they wait on
     * the endpoint, because a reply is owed then, and release it again when they return. Teardown drops the
     * setting. No effect under the real clock or after teardown.
     */
    public function holdTime(bool $holds): void
    {
        $this->clockChoice = $holds;
        $this->applyClock();
    }

    /** Count one more or one fewer call parked on the endpoint, and apply the clock setting. */
    private function waitOnPeer(int $delta): void
    {
        $this->peerWaits += $delta;
        $this->applyClock();
    }

    private function applyClock(): void
    {
        if ($this->torndown) {
            return;
        }
        $released = $this->clockChoice === false;
        $this->scheduler->holdClock($this->handle, $released && $this->peerWaits > 0 ? true : $this->clockChoice);
    }

    /**
     * The throwable that ended the loop and tore the channel down, or null while the channel
     * is up and after a clean close, finish, endpoint EOF, or cancellation. A stuck explicit
     * clock hold ({@see holdTime}) ends it with `ReactorFault('duplex held the virtual clock
     * for N s without input')`; an inbound handler's throw or a reactor refusal ends it with
     * that throwable. Set before teardown, so the close hook reads it. A value, never rethrown.
     */
    public function closedBy(): ?\Throwable
    {
        return $this->closedBy;
    }

    /**
     * Transfer the throwable that ended the loop after teardown and release this
     * channel's reference to it. A clean end transfers null.
     */
    public function takeClosedBy(): ?\Throwable
    {
        if (!$this->teardownComplete) {
            throw new \LogicException('Duplex::takeClosedBy requires completed teardown');
        }
        $closedBy = $this->closedBy;
        $this->closedBy = null;

        return $closedBy;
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

    /** Whether a cancellation started the drain; read through a method for the same reason as {@see isClosing}. */
    private function isDraining(): bool
    {
        return $this->drainCause !== null;
    }

    private function refuseEmitWhenEnded(): void
    {
        if ($this->isClosing() || $this->isDraining()) {
            throw EmitOnClosed::closed();
        }
        if ($this->isFinishing()) {
            throw EmitOnClosed::finished();
        }
    }

    /**
     * Stop the loop and tear the channel down without waiting on the endpoint. Cancels the
     * loop's context and the drain's shield, so a parked loop releases at once whether or
     * not a drain is running; teardown (closing the handle, firing the close hook) runs in
     * the loop's `finally`. Idempotent.
     */
    public function close(): void
    {
        if ($this->closing) {
            return;
        }
        $this->closing = true;
        $this->loopContext?->cancel();
        $this->shield?->cancel();
    }

    /**
     * Close gracefully and wait for the endpoint to finish. Every outbound frame already
     * accepted is written, then the write side is half-closed so the endpoint reads EOF;
     * inbound keeps flowing to the handler until the endpoint closes its end, and that
     * EOF tears the channel down (the close hook fires once). The caller PARKS until the
     * teardown; it never polls.
     *
     * A later {@see emit} throws `EmitOnClosed`, and a lossless emitter parked on a full
     * FIFO wakes and throws the same way: its frame was never accepted. The wait is bounded
     * by `$timeoutSeconds`: when the endpoint has not closed by then the channel is closed
     * and `ReactorFault('duplex_finish_timeout')` is thrown. A cancel or deadline on the
     * caller's scope starts the drain (pending outbound dropped, half-close, the endpoint's
     * EOF awaited for at most {@see CANCEL_DRAIN_SECONDS}), waits for the teardown, and then
     * rethrows that cancellation. A refused half-close closes the channel and is rethrown
     * as its `ReactorFault`. On a channel whose drain is running it waits for the teardown
     * and returns; on one that is already closed, closing, or torn down it returns
     * immediately.
     *
     * @throws EmitOnClosed
     */
    public function finish(float $timeoutSeconds = 2.0): void
    {
        $timeoutNs = Scheduler::timerNanoseconds($timeoutSeconds, 'Duplex::finish');
        $deadlineAt = $this->scheduler->deadlineAfter($timeoutNs, 'Duplex::finish');
        if ($this->closing || $this->torndown) {
            return;
        }
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('Duplex::finish must run inside a scheduled fiber');
        if ($this->isDraining()) {
            $this->awaitDrain($fiber);

            return;
        }
        if ($this->finishing) {
            throw new \LogicException('Duplex::finish is already waiting on this channel');
        }

        $this->finishing = true;
        $this->finishWaiter = $fiber;
        $this->releaseOutboundWaiters();
        $this->startFinishBound($deadlineAt);
        $this->scheduler->armDuplexWritable($this->handle);

        $this->waitOnPeer(1);
        try {
            $this->scheduler->parkBlocked(function (): void {
                $this->finishWaiter = null;
            });
        } catch (CancelSignal $cancel) {
            $this->finishWaiter = null;
            $this->drainAfterCancel($cancel);
            $this->awaitDrain($fiber);

            throw $cancel;
        } catch (\Throwable $wake) {
            $this->finishWaiter = null;
            $this->close();

            throw $wake;
        } finally {
            $this->waitOnPeer(-1);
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
     * still up at expiry, marks the bound expired and closes the channel. Teardown and the
     * start of a drain cancel its scope, so a finish that completes in time leaves no fiber
     * holding that scope open, and a drain is bounded by its own deadline alone.
     */
    private function startFinishBound(int $deadlineAt): void
    {
        $this->owner()->spawn(function (Context $timer) use ($deadlineAt): void {
            if ($this->torndown || $this->isDraining()) {
                return;
            }
            $this->finishTimer = $timer;
            $this->scheduler->parkUntil($deadlineAt);
            if ($this->isTornDown() || $this->isClosing() || $this->isDraining()) {
                return;
            }
            $this->finishExpired = true;
            $this->close();
        });
    }

    /**
     * Park until every outbound frame accepted so far is written to the socket, then
     * return; the channel stays open. The loop resumes the caller on the turn its last
     * pending byte is written. Under coalesce-latest a later emit replaces the slot, and
     * the wait covers the replacement.
     *
     * Returns at once when nothing is pending and every accepted byte was written — on any
     * channel, closed or not. With data pending on a closed, closing, or torn-down channel
     * it throws `ReactorFault('duplex_closed')`, and it throws the same when the channel
     * tears down (a close, the endpoint's EOF, or a cancellation's drain) before that data
     * is written. A cancellation's drain discards pending output; once it has discarded any,
     * every later flush throws `ReactorFault('duplex_closed')`, though nothing is pending.
     * A {@see close} keeps unwritten output pending, so the first rule covers it. The wait
     * is bounded by `$timeoutSeconds`: at expiry it throws
     * `ReactorFault('duplex_flush_timeout')` and the channel stays open, its pending
     * output still queued. A cancel or deadline on the caller's scope propagates as the
     * `CancelSignal`. Calling it from the channel's own inbound handler throws
     * `LogicException`: that handler runs on the only fiber that writes.
     */
    public function flush(float $timeoutSeconds = 2.0): void
    {
        $timeoutNs = Scheduler::timerNanoseconds($timeoutSeconds, 'Duplex::flush');
        $deadlineAt = $this->scheduler->deadlineAfter($timeoutNs, 'Duplex::flush');
        if ($this->outputDropped) {
            throw new ReactorFault('duplex_closed');
        }
        if (!$this->hasPendingOut()) {
            return;
        }
        if ($this->closing || $this->torndown) {
            throw new ReactorFault('duplex_closed');
        }
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('Duplex::flush must run inside a scheduled fiber');
        if ($fiber === $this->loopFiber) {
            throw new \LogicException('Duplex::flush inside the channel\'s own inbound handler');
        }

        $token = ++$this->flushTokens;
        $this->flushWaiters[$token] = $fiber;
        $this->startFlushBound($token, $deadlineAt);
        $this->scheduler->armDuplexWritable($this->handle);

        $this->waitOnPeer(1);
        try {
            $fault = $this->scheduler->parkBlocked(function () use ($token): void {
                unset($this->flushWaiters[$token]);
            });
        } finally {
            $this->waitOnPeer(-1);
            ($this->flushTimers[$token] ?? null)?->cancel();
            unset($this->flushTimers[$token]);
        }

        if ($fault instanceof ReactorFault) {
            throw $fault;
        }
    }

    /**
     * Spawn one flush's bound on the owning scope: a timer fiber that, when that flush is
     * still waiting at expiry, resumes it with `duplex_flush_timeout`. The waiter cancels
     * the timer's scope when it resumes, so a flush that completes in time leaves no fiber
     * holding that scope open.
     */
    private function startFlushBound(int $token, int $deadlineAt): void
    {
        $this->owner()->spawn(function (Context $timer) use ($token, $deadlineAt): void {
            if (!isset($this->flushWaiters[$token])) {
                return;
            }
            $this->flushTimers[$token] = $timer;
            $this->scheduler->parkUntil($deadlineAt);
            $this->resumeFlushWaiter($token, new ReactorFault('duplex_flush_timeout'));
        });
    }

    /** Resume one waiting flush with `$fault`; a no-op when it has already resumed. */
    private function resumeFlushWaiter(int $token, ReactorFault $fault): void
    {
        $fiber = $this->flushWaiters[$token] ?? null;
        if ($fiber === null) {
            return;
        }
        unset($this->flushWaiters[$token]);
        $this->scheduler->resumeBlocked($fiber, $fault);
    }

    /**
     * Resume every waiting flush: with no payload once outbound is fully written, or with
     * the fault each rethrows.
     */
    private function releaseFlushWaiters(?ReactorFault $fault): void
    {
        foreach ($this->flushWaiters as $fiber) {
            $this->scheduler->resumeBlocked($fiber, $fault);
        }
        $this->flushWaiters = [];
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
     * serves both streams until the channel closes or a cancellation starts the drain,
     * runs the drain in this same frame, and rethrows the cancellation that started it
     * once the channel is down. An explicit {@see close} skips the drain. The `finally`
     * guarantees teardown on every exit path — a clean close, a drained cancel, an
     * endpoint EOF, or a frame fault. A throwable other than a cancellation is recorded for
     * {@see closedBy} before teardown runs.
     */
    private function run(Context $loopContext): void
    {
        $this->loopContext = $loopContext;
        $this->loopFiber = \Fiber::getCurrent();
        try {
            try {
                $this->serve();
            } catch (CancelSignal $cancel) {
                if ($this->isClosing()) {
                    throw $cancel;
                }
                $this->drainAfterCancel($cancel);
            }
            $cause = $this->drainCause;
            if ($cause !== null) {
                $this->drainUntilFarSideEof();

                throw $cause;
            }
        } catch (\Throwable $fault) {
            if (!$fault instanceof CancelSignal) {
                $this->closedBy = $fault;
            }

            throw $fault;
        } finally {
            $this->teardown();
        }
    }

    /**
     * Park ONCE per turn on the combined interest and service each side that readied,
     * until the channel closes or a drain starts.
     */
    private function serve(): void
    {
        while (!$this->isClosing() && !$this->isDraining()) {
            $this->halfCloseWhenDrained();
            if ($this->isClosing()) {
                break;
            }
            $readiness = $this->scheduler->parkDuplex($this->handle, $this->hasPendingOut());
            $this->wakes++;
            if ($readiness['readable']) {
                $this->drainInbound();
            }
            if (!$this->isClosing() && $readiness['writable']) {
                $this->drainOutboundStep();
                if (!$this->hasPendingOut()) {
                    $this->releaseFlushWaiters(null);
                }
            }
        }
    }

    /**
     * Start the drain after a cancellation reached the loop or a {@see finish} caller —
     * once; a closed, closing, or torn-down channel has nothing to drain. Pending outbound
     * is dropped (a partly written frame included), which makes every later {@see flush}
     * throw when anything was pending, and parked emitters are released to
     * refuse as on a closed channel; the finish bound is cancelled so the shield's deadline
     * alone bounds the drain. Cancelling the loop's context wakes a loop still serving, so
     * its next turn enters the drain.
     */
    private function drainAfterCancel(CancelSignal $cause): void
    {
        if ($this->drainCause !== null || $this->closing || $this->torndown) {
            return;
        }
        $deadlineAt = $this->scheduler->deadlineAfter(
            (int) (self::CANCEL_DRAIN_SECONDS * 1_000_000_000),
            'a duplex cancellation drain',
        );
        $this->drainCause = $cause;
        $parent = ($this->loopFiber !== null ? $this->scheduler->contextOf($this->loopFiber) : null)
            ?? $this->scheduler->root();
        $this->shield = $parent?->shieldUntil($deadlineAt)
            ?? new RuntimeContext($this->scheduler, null, $deadlineAt);
        $this->finishing = true;
        $this->outputDropped = $this->hasPendingOut();
        $this->pendingSlot = null;
        $this->outQueue = [];
        $this->outFragment = '';
        $this->releaseOutboundWaiters();
        $this->finishTimer?->cancel();
        $this->loopContext?->cancel();
    }

    /**
     * The drain, run by the loop under the shield: half-close once, then deliver inbound
     * until the endpoint's EOF. A refused half-close ends it, and so does a `CancelSignal`
     * from the shield — its deadline, or an explicit {@see close}. The loop's own binding
     * is restored afterwards.
     */
    private function drainUntilFarSideEof(): void
    {
        $fiber = \Fiber::getCurrent();
        $shield = $this->shield;
        if ($fiber === null || $shield === null) {
            return;
        }
        $bound = $this->scheduler->contextOf($fiber);
        $this->scheduler->bindContext($fiber, $shield);
        try {
            $this->halfCloseWhenDrained();
            while (!$this->isClosing()) {
                $readiness = $this->scheduler->parkDuplex($this->handle, false);
                $this->wakes++;
                if ($readiness['readable']) {
                    $this->drainInbound();
                }
            }
        } catch (CancelSignal) {
            /** The shield's deadline or an explicit close ends the drain; teardown follows. */
        } finally {
            $this->restoreBinding($fiber, $bound);
        }
    }

    /**
     * Park `$fiber` under the shield until teardown, then restore its own binding. Its own
     * scope's cancellation cannot release it early; the shield's deadline bounds the wait,
     * and the loop tears the channel down on that same turn.
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    private function awaitDrain(\Fiber $fiber): void
    {
        $shield = $this->shield;
        if ($shield === null || $this->isTornDown()) {
            return;
        }
        $bound = $this->scheduler->contextOf($fiber);
        $this->scheduler->bindContext($fiber, $shield);
        $this->drainWaiters[] = $fiber;
        try {
            $this->scheduler->parkBlocked(function () use ($fiber): void {
                $this->drainWaiters = array_values(array_filter(
                    $this->drainWaiters,
                    static fn (\Fiber $waiter): bool => $waiter !== $fiber,
                ));
            });
        } catch (CancelSignal) {
            /** The shield's deadline: the loop ends the drain and tears down on the same turn. */
        } finally {
            $this->restoreBinding($fiber, $bound);
        }
    }

    /**
     * Rebind `$fiber` to the context it ran under before the shield, or unbind it when it
     * had none.
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    private function restoreBinding(\Fiber $fiber, ?RuntimeContext $bound): void
    {
        if ($bound === null) {
            $this->scheduler->unbindContext($fiber);

            return;
        }
        $this->scheduler->bindContext($fiber, $bound);
    }

    /**
     * Once finishing and every accepted outbound frame is written, shut the write side —
     * exactly once. The endpoint reads EOF; this side keeps reading until the endpoint's
     * own EOF ends the loop. A refused half-close closes the channel and is rethrown by
     * {@see finish}, unless a cancellation started the drain.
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
     * Close the handle (the endpoint sees EOF and runs its cleanup), fire the observable
     * close hook, release terminal references, then resume every parked emitter, finish,
     * drain, and flush caller. A yielding close hook therefore finishes before a waiter
     * observes completed teardown. Runs exactly once: from the loop's `finally`, or from
     * the owner's reap when the loop never started. It withdraws the owner's reap hook, so
     * a channel that ends before its scope is not kept reachable by that scope.
     */
    private function teardown(): void
    {
        if ($this->torndown) {
            return;
        }
        $this->torndown = true;
        $this->finishTimer?->cancel();
        foreach ($this->flushTimers as $timer) {
            $timer->cancel();
        }
        if ($this->reapHook !== null) {
            $this->owner()->forgetReap($this->reapHook);
            $this->reapHook = null;
        }
        $this->scheduler->closeHandle($this->handle);
        $closeHook = $this->closeHook;
        $this->closeHook = null;
        try {
            $closeHook?->__invoke();
        } finally {
            $this->closeHook = null;
            $this->handler = null;
            $this->pendingIn = [];
            $this->loopContext = null;
            $this->loopFiber = null;
            $this->shield = null;
            $this->drainCause = null;
            $this->finishTimer = null;
            $this->flushTimers = [];
            $this->owner = null;
            $this->teardownComplete = true;
            $this->releaseOutboundWaiters();
            if ($this->finishWaiter !== null) {
                $this->scheduler->resumeBlocked($this->finishWaiter, null);
                $this->finishWaiter = null;
            }
            foreach ($this->drainWaiters as $waiter) {
                $this->scheduler->resumeBlocked($waiter, null);
            }
            $this->drainWaiters = [];
            $this->releaseFlushWaiters(new ReactorFault('duplex_closed'));
        }
    }

    /** The owning scope while this channel is live. */
    private function owner(): Context
    {
        return $this->owner ?? throw new \LogicException('duplex owner released before teardown');
    }
}
