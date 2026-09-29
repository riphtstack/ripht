<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Clock;
use Ripht\Native\Reactor;
use Ripht\Outcome\CancelCause;

/**
 * The engine — the Swoole-style reactor on raw PHP Fibers, NO async/await. It
 * drives ready fibers, fires timers, and parks fibers on reactor handles. A
 * fiber suspends INTERNALLY inside a primitive (`Time::sleep`, `Io`, `Cpu`); the
 * caller writes straight-line code. Single carrier thread,
 * cooperative — one fiber runs at a time (non-ZTS safe).
 *
 * `deterministic` mode replaces the real clock with a virtual one advanced to the
 * next timer when nothing else is ready, so tests get a reproducible order + a
 * settable clock. Deterministic virtual time and real fd parks
 * (`parkOnReadable`/`parkOnWritable`) are not meant to mix: virtual time only
 * jumps to the next timer, never to a live handle's readiness, so a run that parks
 * on a real fd must use the real clock.
 */
final class Scheduler
{
    /** @var list<array{0: \Fiber<mixed, mixed, mixed, mixed>, 1: mixed}> fibers ready to start/resume with a value */
    private array $ready = [];

    /** @var list<array{0: int, 1: \Fiber<mixed, mixed, mixed, mixed>}> [dueNs, fiber] timer parks */
    private array $timers = [];

    /**
     * Handles a fiber is parked on, each carrying the interests it armed so a poll wake
     * only resumes a park when a readiness that fired matches one it waited for. A
     * single-interest park (`Io::read` readable, an in-flight `Net::connect` writable)
     * sets one flag; the duplex loop's {@see parkDuplex} sets both, and the resume value
     * reports which readied so the caller services inbound and outbound in one wake (no
     * head-of-line blocking). One registry across all three — no per-interest drift.
     *
     * @var array<int, array{fiber: \Fiber<mixed, mixed, mixed, mixed>, wantReadable: bool, wantWritable: bool}>
     */
    private array $fdParks = [];

    /**
     * Fibers parked on a non-timer/non-fd wait (a channel value/space), each with a
     * cleanup closure that detaches it from its waiter list if its context cancels.
     *
     * @var \SplObjectStorage<\Fiber<mixed, mixed, mixed, mixed>, \Closure>
     */
    private \SplObjectStorage $blocked;

    /** @var list<\Throwable> defects the scheduler caught to protect the loop */
    private array $faults = [];

    /**
     * Which context each live fiber runs under — the binding cancellation uses to
     * decide whether a parked fiber must release. Set by `runFramed` (and the root)
     * when a fiber starts, cleared when it finishes.
     *
     * @var \SplObjectStorage<\Fiber<mixed, mixed, mixed, mixed>, Context>
     */
    private \SplObjectStorage $contexts;

    private int $virtualNs = 0;

    private readonly Reactor $reactor;

    private static ?self $current = null;

    public function __construct(
        private readonly bool $deterministic = false,
        ?Reactor $reactor = null,
    ) {
        $this->reactor = $reactor ?? new Reactor();
        $this->contexts = new \SplObjectStorage();
        $this->blocked = new \SplObjectStorage();
    }

    /**
     * Bind a fiber to the context it runs under (for cancellation targeting).
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    public function bindContext(\Fiber $fiber, Context $context): void
    {
        $this->contexts[$fiber] = $context;
    }

    /** @param \Fiber<mixed, mixed, mixed, mixed> $fiber */
    public function unbindContext(\Fiber $fiber): void
    {
        unset($this->contexts[$fiber]);
    }

    /**
     * The context a fiber is bound to, or null when it is unbound. A fiber that rebinds
     * itself for a while (to wait out a bounded exchange its own cancellation must not cut
     * short) reads its binding here first and restores it afterwards.
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    public function contextOf(\Fiber $fiber): ?Context
    {
        return $this->contexts->offsetExists($fiber) ? $this->contexts[$fiber] : null;
    }

    /** The scheduler driving the current fiber (set during run). */
    public static function current(): self
    {
        return self::$current ?? throw new \LogicException('no scheduler is running on this thread');
    }

    /** Monotonic now: virtual in deterministic mode, else the real clock. */
    public function now(): int
    {
        return $this->deterministic ? $this->virtualNs : Clock::nowNs();
    }

    /**
     * Whether this scheduler runs in deterministic (virtual-time) mode. The in-process
     * fork path ({@see Context::runProcess}) and the closed-by-default effect guard
     * ({@see \Ripht\Net::connect}) both branch on it, so a deterministic test reproduces
     * the real crossing without a spawn and an un-fixtured real effect refuses rather
     * than reaching the outside world.
     */
    public function isDeterministic(): bool
    {
        return $this->deterministic;
    }

    /**
     * Make a fiber ready to run (or resume) with an optional value.
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    public function enqueue(\Fiber $fiber, mixed $value = null): void
    {
        $this->ready[] = [$fiber, $value];
    }

    /** Park the running fiber until `$ns` from now elapses (or its context cancels). */
    public function parkOnTimer(int $ns): void
    {
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('parkOnTimer must run inside a scheduled fiber');
        $this->timers[] = [$this->now() + max(0, $ns), $fiber];
        $signal = \Fiber::suspend();
        if ($signal instanceof CancelSignal) {
            throw $signal;
        }
    }

    /**
     * Park the running fiber until `$handle` is readable, then return. Arms the
     * reactor, records the park, and suspends — the loop resumes the fiber when the
     * poller reports readiness. Interruptible by construction: the resume happens
     * through the scheduler, so cancel-as-event only has to enqueue this fiber
     * early and disarm; the primitive above then observes the cancel on resume. No
     * poll loop, no busy-wait.
     */
    public function parkOnReadable(int $handle): void
    {
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('parkOnReadable must run inside a scheduled fiber');
        $this->reactor->arm($handle, true, false);
        $this->fdParks[$handle] = ['fiber' => $fiber, 'wantReadable' => true, 'wantWritable' => false];
        $signal = \Fiber::suspend();
        if ($signal instanceof CancelSignal) {
            throw $signal;
        }
    }

    /**
     * Park the running fiber until `$handle` is WRITABLE, then return — the connect
     * counterpart to {@see parkOnReadable}. An in-flight `Net::connect` returns its
     * handle before the socket is connected; it arms the handle writable and parks
     * here, and the poller resumes the fiber once the connect completes (writable),
     * whereupon the caller confirms the outcome with `connectResult`. Cancel-aware
     * by the same construction: a context deadline/cancel resumes it as a
     * `CancelSignal`, so a black-holed connect releases on the deadline instead of
     * hanging.
     */
    public function parkOnWritable(int $handle): void
    {
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('parkOnWritable must run inside a scheduled fiber');
        $this->reactor->arm($handle, false, true);
        $this->fdParks[$handle] = ['fiber' => $fiber, 'wantReadable' => false, 'wantWritable' => true];
        $signal = \Fiber::suspend();
        if ($signal instanceof CancelSignal) {
            throw $signal;
        }
    }

    /**
     * The single-owner duplex loop's COMBINED park: arm the handle readable (always)
     * plus writable (only when `$armWritable`, i.e. the caller has pending outbound),
     * park ONCE, and return which interests readied. Built entirely on the one
     * fd-readiness reactor — no native or reactor change.
     *
     * Readable and writable are reported independently so the caller can service inbound
     * and outbound in the SAME wake: a full outbound (writable not ready) never delays
     * inbound delivery (no head-of-line blocking). Arming writable ONLY when there is
     * pending is what stops a perpetually-writable idle socket from busy-waking under
     * level-triggering. Cancel-aware by the same construction as the single-interest
     * parks: a context deadline/cancel resumes it as a `CancelSignal`.
     *
     * @return array{readable: bool, writable: bool}
     */
    public function parkDuplex(int $handle, bool $armWritable): array
    {
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('parkDuplex must run inside a scheduled fiber');
        $this->reactor->arm($handle, true, $armWritable);
        $this->fdParks[$handle] = ['fiber' => $fiber, 'wantReadable' => true, 'wantWritable' => $armWritable];
        $signal = \Fiber::suspend();
        if ($signal instanceof CancelSignal) {
            throw $signal;
        }

        /** @var array{readable: bool, writable: bool} $signal */
        return $signal;
    }

    /**
     * Add WRITABLE interest to a duplex loop that is CURRENTLY parked readable-only,
     * and re-arm the reactor — the emit-time nudge. When outbound goes from empty to
     * pending while the single-owner loop sits parked (it armed writable only when it
     * had pending), the loop would otherwise not wake to drain until the next readable
     * event; this makes the level-triggered poll report the (already-)writable socket
     * and resume the loop at once. A no-op when the handle is not parked (the loop is
     * running and will re-evaluate its own arming on its next park) or already wants
     * writable.
     */
    public function armDuplexWritable(int $handle): void
    {
        if (!isset($this->fdParks[$handle]) || $this->fdParks[$handle]['wantWritable']) {
            return;
        }
        $this->fdParks[$handle]['wantWritable'] = true;
        $this->reactor->arm($handle, true, true);
    }

    /**
     * Park the running fiber on a non-timer/non-fd wait (a channel value or space).
     * `$onCancel` runs — once — if the context cancels or the scheduler deadlocks
     * before the parker resumes it, to detach the fiber from its waiter list. The
     * parker wakes it with `resumeBlocked`; a cancel/deadlock wakes it here as a
     * thrown event. Returns the resume payload (a `Delivered` / `Closed` marker).
     *
     * @param \Closure(): void $onCancel  detach-from-waiter-list cleanup, run once on cancel/deadlock
     */
    public function parkBlocked(\Closure $onCancel): mixed
    {
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('parkBlocked must run inside a scheduled fiber');
        $this->blocked->offsetSet($fiber, $onCancel);
        $signal = \Fiber::suspend();
        if ($signal instanceof CancelSignal || $signal instanceof SchedulerFault) {
            throw $signal;
        }

        return $signal;
    }

    /**
     * Resume a blocked fiber normally with a payload (the parker — a channel peer —
     * calls this). Its cancel cleanup is dropped without running.
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    public function resumeBlocked(\Fiber $fiber, mixed $payload): void
    {
        unset($this->blocked[$fiber]);
        $this->ready[] = [$fiber, $payload];
    }

    /**
     * Whether a parked fiber's context is cancelled — a channel peer skips such a
     * waiter on delivery, leaving it for `wakeCancelled` (so a cancelled receiver
     * never swallows a rendezvous value).
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    public function isFiberCancelled(\Fiber $fiber): bool
    {
        return $this->contextOf($fiber)?->cancelled() ?? false;
    }

    /**
     * Mint a connected socket pair (opaque read/write handles) on the reactor.
     *
     * @return array{read: int, write: int}
     */
    public function pipe(): array
    {
        return $this->reactor->pipe();
    }

    /** Read up to `$max` bytes from a handle (call after a readable park). */
    public function fdRead(int $handle, int $max): string
    {
        return $this->reactor->read($handle, $max);
    }

    /** Write bytes to a handle; returns the count written. */
    public function fdWrite(int $handle, string $data): int
    {
        return $this->reactor->write($handle, $data);
    }

    /** Offload `$workUnits` of CPU work to a Rust thread; returns the read handle to park on. */
    public function offload(int $workUnits): int
    {
        return $this->reactor->offload($workUnits);
    }

    /** Connect outbound; returns an opaque reactor handle usable with the fd ops. */
    public function connect(string $host, int $port, bool $tls): int
    {
        return $this->reactor->connect($host, $port, $tls);
    }

    /** Confirm an in-flight connect's outcome; call after a writable park (throws `ReactorFault` on refusal). */
    public function connectResult(int $handle): void
    {
        $this->reactor->connectResult($handle);
    }

    /** Close a reactor handle (disarms first). */
    public function closeHandle(int $handle): void
    {
        unset($this->fdParks[$handle]);
        $this->reactor->close($handle);
    }

    /** Half-close a socket handle's write side; its read side and any park on it stay live. */
    public function fdShutdownWrite(int $handle): void
    {
        $this->reactor->shutdownWrite($handle);
    }

    /** Drive fibers to completion. Call once from the main context. */
    public function run(): void
    {
        $previous = self::$current;
        self::$current = $this;
        try {
            while ($this->ready !== [] || $this->parkedCount() > 0) {
                while ($this->ready !== []) {
                    [$fiber, $value] = array_shift($this->ready);
                    $this->step($fiber, $value);
                }
                /**
                 * The inner loop drained everything ready; if fibers are still
                 * parked, block until an event wakes one (or resolve a deadlock).
                 */
                if ($this->parkedCount() > 0) {
                    $this->waitForEvents();
                }
            }
        } finally {
            self::$current = $previous;
        }
    }

    /**
     * Nothing is ready — block until the next event wakes a fiber. Order:
     * (1) release any parked fiber whose context is cancelled (explicit / parent /
     * sibling-fault / deadline already elapsed) as a CancelSignal event; if any
     * woke, return and let the loop run them. (2) Otherwise block until the soonest
     * wake — a timer due OR a parked context's deadline — bounding the poller so a
     * deadline on an fd-parked fiber still fires. Deadlines that elapse during the
     * wait are caught by step (1) on the next turn.
     */
    private function waitForEvents(): void
    {
        if ($this->wakeCancelled()) {
            return;
        }

        $wake = $this->nextWakeNs();

        if ($this->fdParks !== []) {
            $timeoutNs = $wake === null ? null : max(0, $wake - $this->now());
            foreach ($this->reactor->poll($timeoutNs) as $event) {
                $handle = $event['handle'];
                if (!isset($this->fdParks[$handle])) {
                    continue;
                }
                $park = $this->fdParks[$handle];
                $readable = $park['wantReadable'] && $event['readable'];
                $writable = $park['wantWritable'] && $event['writable'];
                if (!$readable && !$writable) {
                    continue;
                }
                unset($this->fdParks[$handle]);
                $this->reactor->disarm($handle);
                /**
                 * The readiness is the resume value: {@see parkDuplex} reads it to learn
                 * which interests fired; the single-interest parks ignore it (they check
                 * only for a `CancelSignal`).
                 */
                $this->ready[] = [$park['fiber'], ['readable' => $readable, 'writable' => $writable]];
            }
            $this->fireDueTimers($this->now());

            return;
        }

        /**
         * A timer due, or a deadline on a timer/blocked-parked fiber to wait for.
         * (A pure deadline fires nothing here; step (1) releases it next turn.)
         */
        if ($wake !== null) {
            if ($this->deterministic) {
                $this->virtualNs = $wake;
            } else {
                /**
                 * A blind `usleep` bounded by the soonest timer/deadline. Correct
                 * because this branch is reached only with no fd parked, and the loop
                 * consumes no process-events (signal / child-exit / cross-fork
                 * notify), so nothing can interrupt the wait. A loop that reacts to
                 * process-events needs a bounded reactor wait here instead (a zero-fd
                 * `poll(timeout)` or the reserved `ripht_reactor_wait` unified-wait
                 * native), so one kernel wait handles the timeout OR a lifecycle event.
                 */
                $waitUs = intdiv($wake - $this->now(), 1_000);
                if ($waitUs > 0) {
                    usleep($waitUs);
                }
            }
            $this->fireDueTimers($this->now());

            return;
        }

        /**
         * Nothing ready, no timer, no fd, no deadline anywhere — only blocked fibers
         * that nothing can ever wake. That is a deadlock; fault them all so the tree
         * drains through the normal HostFault teardown instead of hanging.
         */
        if ($this->blocked->count() > 0) {
            $this->faultDeadlocked();
        }
    }

    /** Resume every blocked fiber with a `SchedulerFault('deadlock')` (unbreakable cycle). */
    private function faultDeadlocked(): void
    {
        foreach (iterator_to_array($this->blocked) as $fiber) {
            $onCancel = $this->blocked[$fiber];
            unset($this->blocked[$fiber]);
            $onCancel();
            $this->ready[] = [$fiber, new SchedulerFault('deadlock')];
        }
    }

    /**
     * Release every parked fiber whose context is cancelled, resuming it with a
     * `CancelSignal` carrying the cause the scheduler knows. Returns whether any
     * fiber was woken.
     */
    private function wakeCancelled(): bool
    {
        $woke = false;

        $keptTimers = [];
        foreach ($this->timers as [$due, $fiber]) {
            $context = $this->contextOf($fiber);
            if ($context !== null && $context->cancelled()) {
                $this->ready[] = [$fiber, $this->cancelSignalFor($context)];
                $woke = true;
            } else {
                $keptTimers[] = [$due, $fiber];
            }
        }
        $this->timers = $keptTimers;

        foreach ($this->fdParks as $handle => $park) {
            $fiber = $park['fiber'];
            $context = $this->contextOf($fiber);
            if ($context !== null && $context->cancelled()) {
                unset($this->fdParks[$handle]);
                $this->reactor->disarm($handle);
                $this->ready[] = [$fiber, $this->cancelSignalFor($context)];
                $woke = true;
            }
        }

        /**
         * Snapshot before touching: detaching from an SplObjectStorage mid-foreach
         * can skip entries. Run the cleanup (detach from the channel's waiter list)
         * BEFORE enqueuing the cancel, so no peer sees a half-dead waiter.
         */
        foreach (iterator_to_array($this->blocked) as $fiber) {
            $context = $this->contextOf($fiber);
            if ($context !== null && $context->cancelled()) {
                $onCancel = $this->blocked[$fiber];
                unset($this->blocked[$fiber]);
                $onCancel();
                $this->ready[] = [$fiber, $this->cancelSignalFor($context)];
                $woke = true;
            }
        }

        return $woke;
    }

    private function cancelSignalFor(Context $context): CancelSignal
    {
        return new CancelSignal($context->effectiveCancelCause() ?? CancelCause::Explicit);
    }

    /**
     * The soonest instant the loop must wake: the earliest timer due, or the
     * earliest deadline on any parked fiber's context — whichever is first.
     */
    private function nextWakeNs(): ?int
    {
        $wake = $this->soonestDue();

        $consider = static function (?int $deadline) use (&$wake): void {
            if ($deadline !== null && ($wake === null || $deadline < $wake)) {
                $wake = $deadline;
            }
        };
        foreach ($this->timers as [, $fiber]) {
            $consider($this->contextOf($fiber)?->deadlineAt());
        }
        foreach ($this->fdParks as $park) {
            $consider($this->contextOf($park['fiber'])?->deadlineAt());
        }
        foreach (iterator_to_array($this->blocked) as $fiber) {
            $consider($this->contextOf($fiber)?->deadlineAt());
        }

        return $wake;
    }

    /** How many fibers are parked across all three registries (loop-liveness predicate). */
    private function parkedCount(): int
    {
        return count($this->timers) + count($this->fdParks) + $this->blocked->count();
    }

    /** @return list<\Throwable> defects caught (a consumer's Frame classifies; scheduler safety only) */
    public function faults(): array
    {
        return $this->faults;
    }

    /** @param \Fiber<mixed, mixed, mixed, mixed> $fiber */
    private function step(\Fiber $fiber, mixed $value): void
    {
        try {
            if (!$fiber->isStarted()) {
                $fiber->start();
            } elseif ($fiber->isSuspended()) {
                $fiber->resume($value);
            }
        } catch (\Throwable $defect) {
            $this->faults[] = $defect;
        }
    }

    /** Move every timer due at `$now` onto the ready queue (no waiting). */
    private function fireDueTimers(int $now): void
    {
        $remaining = [];
        foreach ($this->timers as [$due, $fiber]) {
            if ($due <= $now) {
                $this->ready[] = [$fiber, null];
            } else {
                $remaining[] = [$due, $fiber];
            }
        }
        $this->timers = $remaining;
    }

    /** @return int|null the soonest timer due time, or null when no timers are parked */
    private function soonestDue(): ?int
    {
        $soonest = null;
        foreach ($this->timers as [$due]) {
            if ($soonest === null || $due < $soonest) {
                $soonest = $due;
            }
        }

        return $soonest;
    }
}
