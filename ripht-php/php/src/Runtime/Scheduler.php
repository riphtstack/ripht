<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Clock;
use Ripht\Contract\CancelCause;
use Ripht\Native\Reactor;

/**
 * The engine — the Swoole-style reactor on raw PHP Fibers, NO async/await. It
 * drives ready fibers, fires timers, and (from C2) parks fibers on reactor
 * handles. A fiber suspends INTERNALLY inside a primitive (`Time::sleep`, later
 * `Io`/`Cpu`); the caller writes straight-line code. Single carrier thread,
 * cooperative — one fiber runs at a time (non-ZTS safe).
 *
 * `deterministic` mode replaces the real clock with a virtual one advanced to the
 * next timer when nothing else is ready, so tests get a reproducible order + a
 * settable clock.
 */
final class Scheduler
{
    /** @var list<array{0: \Fiber<mixed, mixed, mixed, mixed>, 1: mixed}> fibers ready to start/resume with a value */
    private array $ready = [];

    /** @var list<array{0: int, 1: \Fiber<mixed, mixed, mixed, mixed>}> [dueNs, fiber] timer parks */
    private array $timers = [];

    /** @var array<int, \Fiber<mixed, mixed, mixed, mixed>> handle => fiber parked on that handle's readability */
    private array $fdParks = [];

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

    public function __construct(private readonly bool $deterministic = false, ?Reactor $reactor = null)
    {
        $this->reactor = $reactor ?? new Reactor();
        $this->contexts = new \SplObjectStorage();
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
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    private function contextOf(\Fiber $fiber): ?Context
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
     * through the scheduler, so C3's cancel-as-event only has to enqueue this fiber
     * early and disarm; the primitive above then observes the cancel on resume. No
     * poll loop, no busy-wait.
     */
    public function parkOnReadable(int $handle): void
    {
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('parkOnReadable must run inside a scheduled fiber');
        $this->reactor->arm($handle, true, false);
        $this->fdParks[$handle] = $fiber;
        $signal = \Fiber::suspend();
        if ($signal instanceof CancelSignal) {
            throw $signal;
        }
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

    /** Close a reactor handle (disarms first). */
    public function closeHandle(int $handle): void
    {
        unset($this->fdParks[$handle]);
        $this->reactor->close($handle);
    }

    /** Drive fibers to completion. Call once from the main context. */
    public function run(): void
    {
        $previous = self::$current;
        self::$current = $this;
        try {
            while ($this->ready !== [] || $this->timers !== [] || $this->fdParks !== []) {
                while ($this->ready !== []) {
                    [$fiber, $value] = array_shift($this->ready);
                    $this->step($fiber, $value);
                }
                // The inner loop drained everything ready; if fibers are still
                // parked, block until an event wakes one.
                if ($this->timers !== [] || $this->fdParks !== []) {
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
                if (($event['readable'] || $event['writable']) && isset($this->fdParks[$handle])) {
                    $fiber = $this->fdParks[$handle];
                    unset($this->fdParks[$handle]);
                    $this->reactor->disarm($handle);
                    $this->ready[] = [$fiber, null];
                }
            }
            $this->fireDueTimers($this->now());

            return;
        }

        // Timer-only (a wake may be a deadline with no timer due — then no timer
        // fires and step (1) releases the deadlined fiber on the next turn).
        if ($wake === null) {
            return;
        }
        if ($this->deterministic) {
            $this->virtualNs = $wake;
        } else {
            $waitUs = intdiv($wake - $this->now(), 1_000);
            if ($waitUs > 0) {
                usleep($waitUs);
            }
        }
        $this->fireDueTimers($this->now());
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

        foreach ($this->fdParks as $handle => $fiber) {
            $context = $this->contextOf($fiber);
            if ($context !== null && $context->cancelled()) {
                unset($this->fdParks[$handle]);
                $this->reactor->disarm($handle);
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
        foreach ($this->fdParks as $fiber) {
            $consider($this->contextOf($fiber)?->deadlineAt());
        }

        return $wake;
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
