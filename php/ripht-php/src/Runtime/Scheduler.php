<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Clock;
use Ripht\Local\Bindings;
use Ripht\Native\Reactor;
use Ripht\Native\ReactorFault;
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
 * settable clock. Virtual time only jumps to the next timer, never to a live handle's
 * readiness, so a parked fd holds the clock: while one is parked the loop waits for
 * input in real time. A duplex whose owner knows the endpoint owes nothing releases
 * the clock ({@see holdClock}); with every parked handle released and nothing
 * readable, the loop jumps to the next timer.
 */
final class Scheduler
{
    /** The largest single read from the signal handle; a signal frame is a few dozen bytes. */
    private const int SIGNAL_READ = 4096;

    /** How long {@see awaitSignalSubscription} waits for the `subscribed` frame. */
    private const int SUBSCRIPTION_WAIT_NS = 250_000_000;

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

    /**
     * Fibers parked by {@see parkHold}, each with the context whose cancel releases it. A
     * hold is the one park a signal watch counts as a wake source for ({@see
     * waitForEvents}), because it states that only a cancel or a signal ends it.
     *
     * @var list<array{fiber: \Fiber<mixed, mixed, mixed, mixed>, context: Context}>
     */
    private array $holds = [];

    /** How many times the loop waited with nothing ready; see {@see diagnostics}. */
    private int $waits = 0;

    /** @var list<\Throwable> defects the scheduler caught to protect the loop */
    private array $faults = [];

    /**
     * Which context each live fiber runs under — the binding cancellation uses to
     * decide whether a parked fiber must release — and the wakes it counted under it. Set
     * by `runFramed` (and the root) when a fiber starts, cleared when it finishes.
     *
     * @var \SplObjectStorage<\Fiber<mixed, mixed, mixed, mixed>, Binding>
     */
    private \SplObjectStorage $contexts;

    /**
     * The daemon signal watch: a readable handle carrying length-prefixed signal frames,
     * the callback each observed cause is handed to, and the bytes of a partial frame.
     * It is armed readable once and stays armed (the reactor is level-triggered). It is
     * not a park: {@see parkedCount} excludes it, so it never keeps {@see run} alive, and
     * {@see wakeCancelled} never touches it.
     *
     * @var array{handle: int, onSignal: \Closure(CancelCause): void, buffer: string}|null
     */
    private ?array $signalWatch = null;

    /**
     * Each scheduled fiber's fiber-local record ({@see \Ripht\Local\Shared},
     * {@see \Ripht\Local\Unshared}). A fiber is registered by {@see fiber} and nowhere else;
     * a fiber this map does not know — a user-created `\Fiber`, a foreign event loop's
     * fiber, PHP's destructor fiber — reads as having no bindings.
     *
     * @var \WeakMap<\Fiber<mixed, mixed, mixed, mixed>, Bindings>
     */
    private \WeakMap $bindings;

    /**
     * The idle notification: the callback and the threshold an idle period must reach.
     *
     * @var array{afterNs: int, callback: \Closure(): void}|null
     */
    private ?array $idle = null;

    /** When the open idle period reaches its threshold; null while none is open. */
    private ?int $idleDue = null;

    /** Whether the callback already fired for the current idle period. */
    private bool $idleFired = false;

    private int $virtualNs = 0;

    /**
     * The clock state each handle set through {@see holdClock}: true for an explicit hold,
     * false for a release. A parked handle with no entry holds the clock but never reaches
     * the held-clock limit. Recorded in deterministic mode only, and dropped by
     * {@see closeHandle}.
     *
     * @var array<int, bool>
     */
    private array $clockHolds = [];

    /**
     * When the loop started waiting, on the real monotonic clock, with an explicitly held
     * handle parked and no I/O served since; null while no such wait is open.
     */
    private ?int $heldSinceNs = null;

    private readonly Reactor $reactor;

    /** Rotates where each {@see Channel::select} starts its scan, for fairness across channels. */
    private int $selectRotor = 0;

    private static ?self $current = null;

    /** The run's root context, set once by {@see adoptRoot}. */
    private ?Context $root = null;

    /**
     * @param int $heldClockLimitNs how long, in real nanoseconds, an explicitly held handle
     *        may keep the deterministic clock waiting without input before the fibers parked
     *        on it resume with a `ReactorFault`
     * @param int $wallFromNs the nanoseconds the virtual wall clock had already run when this
     *        deterministic scheduler started; read through {@see wallNs}
     */
    public function __construct(
        private readonly bool $deterministic = false,
        ?Reactor $reactor = null,
        private readonly int $heldClockLimitNs = 10_000_000_000,
        private readonly int $wallFromNs = 0,
    ) {
        $this->reactor = $reactor ?? new Reactor();
        $this->contexts = new \SplObjectStorage();
        $this->blocked = new \SplObjectStorage();
        $this->bindings = new \WeakMap();
    }

    /**
     * Create a fiber this scheduler runs, with its fiber-local record built from
     * `$inherit` (the spawning fiber's record, or null to start empty). Every fiber the
     * runtime schedules is made here, so the record exists before the body runs and is
     * released when the body ends — by return, throw, or destruction while suspended.
     *
     * @internal
     *
     * @param \Closure(): void $body
     * @return \Fiber<mixed, mixed, mixed, mixed>
     */
    public function fiber(\Closure $body, ?Bindings $inherit): \Fiber
    {
        $bindings = Bindings::spawnedFrom($inherit);
        $fiber = new \Fiber(static function () use ($body, $bindings): void {
            try {
                $body();
            } finally {
                $bindings->release();
            }
        });
        $this->bindings[$fiber] = $bindings;

        return $fiber;
    }

    /**
     * The fiber-local record of the running fiber, or null when no scheduler is running,
     * no fiber is running, or the running fiber was not made by {@see fiber}.
     *
     * @internal
     */
    public static function currentBindings(): ?Bindings
    {
        $scheduler = self::$current;
        if ($scheduler === null) {
            return null;
        }
        $fiber = \Fiber::getCurrent();
        if ($fiber === null) {
            return null;
        }

        return $scheduler->bindings[$fiber] ?? null;
    }

    /**
     * The index among `$count` channels where the next {@see Channel::select} starts its
     * scan; each call moves the start one further.
     *
     * @internal
     */
    public function selectStart(int $count): int
    {
        return $this->selectRotor++ % $count;
    }

    /**
     * Run `$body` in the current fiber with an empty fiber-local record, then restore the
     * fiber's own. Fibers spawned inside `$body` inherit nothing from the caller. Outside
     * a scheduled fiber `$body` just runs.
     *
     * @internal
     *
     * @template R
     *
     * @param \Closure(): R $body
     * @return R
     */
    public function isolated(\Closure $body): mixed
    {
        $fiber = \Fiber::getCurrent();
        if ($fiber === null) {
            return $body();
        }

        return $this->isolatedIn($fiber, $body);
    }

    /**
     * @template R
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     * @param \Closure(): R $body
     * @return R
     */
    private function isolatedIn(\Fiber $fiber, \Closure $body): mixed
    {
        $own = $this->bindings[$fiber] ?? null;
        if ($own === null) {
            return $body();
        }
        $empty = Bindings::spawnedFrom(null);
        $this->bindings[$fiber] = $empty;
        try {
            return $body();
        } finally {
            $empty->release();
            $this->bindings[$fiber] = $own;
        }
    }

    /**
     * How many fiber-local records are held for fibers whose body has not ended and whose
     * bound context `$scope` encloses. Walks the live records at read time.
     *
     * @internal
     */
    public function liveBindingsUnder(Context $scope): int
    {
        $live = 0;
        foreach ($this->bindings as $fiber => $bindings) {
            if (!$bindings->released && $scope->encloses($this->contextOf($fiber))) {
                $live++;
            }
        }

        return $live;
    }

    /**
     * How many times fibers bound under `$scope` resumed from a park since they were bound:
     * the counts their contexts have not absorbed yet.
     *
     * @internal
     */
    public function pendingWakesUnder(Context $scope): int
    {
        return $this->pendingWakes($scope->encloses(...));
    }

    /** @param \Closure(Context): bool $counts */
    private function pendingWakes(\Closure $counts): int
    {
        $wakes = 0;
        foreach ($this->contexts as $fiber) {
            $binding = $this->contexts[$fiber];
            if ($binding->wakes > 0 && $counts($binding->context)) {
                $wakes += $binding->wakes;
            }
        }

        return $wakes;
    }

    /**
     * Record the run's root context: the one whose readings count every fiber in the run.
     *
     * @internal
     */
    public function adoptRoot(Context $root): void
    {
        $this->root = $root;
    }

    /** Break the run's completed root/scheduler reference after root teardown. @internal */
    public function releaseRoot(): void
    {
        $this->root = null;
    }

    /**
     * The run's root context, or null before a {@see Runtime} adopted one.
     *
     * @internal
     */
    public function root(): ?Context
    {
        return $this->root;
    }

    /**
     * Bind a fiber to the context it runs under (for cancellation targeting). A binding it
     * replaces hands its wakes to the context it named.
     *
     * @internal
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    public function bindContext(\Fiber $fiber, Context $context): void
    {
        $this->unbindContext($fiber);
        $this->contexts[$fiber] = new Binding($context);
    }

    /**
     * Drop a fiber's context binding once it finishes, handing its wakes to that context.
     *
     * @internal
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    public function unbindContext(\Fiber $fiber): void
    {
        $binding = $this->contexts[$fiber] ?? null;
        if ($binding === null) {
            return;
        }
        unset($this->contexts[$fiber]);
        if ($binding->wakes > 0) {
            $binding->context->absorbWakes($binding->wakes);
        }
    }

    /**
     * The context a fiber is bound to, or null when it is unbound. A fiber that rebinds
     * itself for a while (to wait out a bounded exchange its own cancellation must not cut
     * short) reads its binding here first and restores it afterwards.
     *
     * @internal
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    public function contextOf(\Fiber $fiber): ?Context
    {
        return $this->contexts->offsetExists($fiber) ? $this->contexts[$fiber]->context : null;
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
     * Nanoseconds the virtual wall clock has run: `now()` plus the epoch the runtime started at.
     *
     * @throws ClockRefused on a real-time scheduler, whose wall clock is the system's, and when
     *         the sum would exceed `PHP_INT_MAX` (it is refused, never promoted to a float)
     */
    public function wallNs(): int
    {
        if (!$this->deterministic) {
            throw ClockRefused::realWall();
        }
        if ($this->virtualNs > PHP_INT_MAX - $this->wallFromNs) {
            throw ClockRefused::wallOverflow($this->virtualNs, $this->wallFromNs);
        }

        return $this->virtualNs + $this->wallFromNs;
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

    /** Convert a float timer duration without allowing PHP's float-to-int overflow behavior. @internal */
    public static function timerNanoseconds(float $seconds, string $operation): int
    {
        if (!is_finite($seconds)) {
            throw ClockRefused::duration($operation, $seconds);
        }
        $nanoseconds = max(0.0, $seconds) * 1_000_000_000;
        if ($nanoseconds >= (float) PHP_INT_MAX) {
            throw ClockRefused::duration($operation, $seconds);
        }

        return (int) $nanoseconds;
    }

    /** Add a timer delay to this scheduler's clock without wrapping or saturating. @internal */
    public function deadlineAfter(int $nanoseconds, string $operation): int
    {
        $delay = max(0, $nanoseconds);
        $now = $this->now();
        if ($now > PHP_INT_MAX - $delay) {
            throw ClockRefused::deadlineOverflow($operation, $now, $delay);
        }

        return $now + $delay;
    }

    /** Park the running fiber until `$ns` from now elapses (or its context cancels). */
    public function parkOnTimer(int $ns): void
    {
        $this->parkUntil($this->deadlineAfter($ns, 'a scheduled timer'));
    }

    /** Park the running fiber until an already-checked absolute deadline. @internal */
    public function parkUntil(int $deadlineNs): void
    {
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('a timer park must run inside a scheduled fiber');
        $this->timers[] = [$deadlineNs, $fiber];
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
        if ($signal instanceof CancelSignal || $signal instanceof ReactorFault) {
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
     * Park the running fiber until `$context`, or the context the fiber runs under, is
     * cancelled, and end it by throwing the cancel's `CancelSignal`. Nothing else resumes
     * it: no timer, no channel peer, no fd. That is what makes the park explicit, and what
     * lets the loop block on the reactor with no bound while a signal watch is live: the
     * watch counts as a wake source for this park only, so a plain channel wait beside it
     * is still a deadlock when nothing can wake it ({@see waitForEvents}).
     *
     * With no wake source at all (no live watch on the real clock, no timer, no deadline)
     * the loop resumes the fiber with `SchedulerFault('hold_unwakeable')` instead of
     * waiting for a cancel nothing can deliver.
     *
     * @throws CancelSignal when the context is cancelled, at once when it already is
     * @throws SchedulerFault when nothing can ever end the hold
     */
    public function parkHold(Context $context): never
    {
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('parkHold must run inside a scheduled fiber');
        $context->checkpoint();
        $this->holds[] = ['fiber' => $fiber, 'context' => $context];
        $signal = \Fiber::suspend();
        if ($signal instanceof CancelSignal || $signal instanceof SchedulerFault) {
            throw $signal;
        }

        throw new \LogicException('a hold ends only by a cancel or a fault');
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

    /** Close a reactor handle (disarms first) and drop its clock state. */
    public function closeHandle(int $handle): void
    {
        unset($this->fdParks[$handle], $this->clockHolds[$handle]);
        $this->reactor->close($handle);
    }

    /**
     * Set whether a fiber parked on `$handle` through {@see parkDuplex} holds the
     * deterministic clock. `true` holds it explicitly: the loop waits for input, and once it
     * has waited {@see $heldClockLimitNs} of real time with nothing served the parked fiber
     * resumes with `ReactorFault`. `false` releases it: with every parked handle released and
     * nothing readable, the loop advances virtual time to the next timer. `null` returns the
     * handle to untracked, which holds the clock with no limit. A no-op under the real clock.
     * {@see closeHandle} drops the state.
     */
    public function holdClock(int $handle, ?bool $holds): void
    {
        if (!$this->deterministic) {
            return;
        }
        if ($holds === null) {
            unset($this->clockHolds[$handle]);

            return;
        }
        $this->clockHolds[$handle] = $holds;
    }

    /**
     * How many handles have a clock state recorded through {@see holdClock}.
     *
     * @internal
     */
    public function clockStates(): int
    {
        return count($this->clockHolds);
    }

    /**
     * A snapshot of the whole run: every live fiber-local record, every wake under the root
     * context, and how often the loop waited and how it polled. With no root context adopted,
     * the wakes are those of the bindings still live.
     */
    public function diagnostics(): RunDiagnostics
    {
        $live = 0;
        foreach ($this->bindings as $bindings) {
            if (!$bindings->released) {
                $live++;
            }
        }
        $wakes = $this->root?->diagnostics()->wakes ?? $this->pendingWakes(static fn (): bool => true);
        $polls = $this->reactor->pollCounts();

        return new RunDiagnostics(
            $live,
            $wakes,
            $this->waits,
            $polls['unbounded'],
            $polls['bounded'],
            $polls['longestBoundNs'],
        );
    }

    /** Half-close a socket handle's write side; its read side and any park on it stay live. */
    public function fdShutdownWrite(int $handle): void
    {
        $this->reactor->shutdownWrite($handle);
    }

    /**
     * Watch `$handle` for signal frames, handing `$onSignal` the cause of each one. The
     * watch owns the handle from here: {@see unwatchSignals} and an end of stream both
     * close it. Each frame is the length-prefixed JSON `{"kind":"signal","signal":…}` with
     * `interrupt` or `terminate`; any other body is ignored, and an oversized length
     * prefix ends the watch. `$onSignal` runs on the scheduler loop, outside every fiber,
     * so it records the cause (a `cancelWith`) and returns; the cancel releases the
     * parked fibers on the loop's next turn.
     *
     * While the watch is live the loop never sleeps blindly: a wait with only timers or
     * deadlines parked polls the reactor bounded by the soonest of them, so a frame wakes
     * it at once. A loop with nothing but blocked fibers still settles as a deadlock; it
     * first reads any frame already waiting, so a pending signal wins over the fault.
     *
     * @param \Closure(CancelCause): void $onSignal
     */
    public function watchSignals(int $handle, \Closure $onSignal): void
    {
        if ($this->signalWatch !== null) {
            throw new \LogicException('a signal watch is already live on this scheduler');
        }
        try {
            $this->reactor->arm($handle, true, false);
        } catch (ReactorFault $fault) {
            $this->reactor->close($handle);

            throw $fault;
        }
        $this->signalWatch = ['handle' => $handle, 'onSignal' => $onSignal, 'buffer' => ''];
    }

    /** End the signal watch and close its handle; a no-op when no watch is live. */
    public function unwatchSignals(): void
    {
        if ($this->signalWatch === null) {
            return;
        }
        $handle = $this->signalWatch['handle'];
        $this->signalWatch = null;
        $this->reactor->close($handle);
    }

    /**
     * Wait up to 250 ms for the watch's `{"kind":"subscribed"}` frame, the host's word that
     * a signal from here on is framed rather than forcing the exit. Returns the moment it
     * arrives. A signal frame read first is handed to the watch callback and the wait goes
     * on; an end of stream ends the watch and the wait; with no frame in the bound the
     * watch stays live. A no-op when no watch is live. Call it before {@see run}, so the
     * loop starts its fibers subscribed.
     */
    public function awaitSignalSubscription(): void
    {
        $started = hrtime(true);
        if ($started > PHP_INT_MAX - self::SUBSCRIPTION_WAIT_NS) {
            throw ClockRefused::deadlineOverflow('the signal subscription wait', $started, self::SUBSCRIPTION_WAIT_NS);
        }
        $deadline = $started + self::SUBSCRIPTION_WAIT_NS;
        while ($this->signalWatch !== null) {
            $remainingNs = $deadline - hrtime(true);
            if ($remainingNs <= 0) {
                return;
            }
            foreach ($this->reactor->poll($remainingNs) as $event) {
                if ($this->signalWatch === null || $event['handle'] !== $this->signalWatch['handle'] || !$event['readable']) {
                    continue;
                }
                if ($this->serviceSignalWatch()) {
                    return;
                }
            }
        }
    }

    /**
     * Run `$callback` once per idle period that lasts at least `$afterNs`. An idle period
     * starts when the loop first waits after fibers ran and ends when the next fiber steps;
     * it is measured on {@see now}, so under the deterministic clock the wait jumps virtual
     * time to the due point when it comes before the next wake. The hook is not a park: it
     * never keeps {@see run} alive, and it never fires while the loop settles a deadlock or
     * after the loop drained. `$callback` runs on the loop outside every fiber, so a park
     * inside it throws; any throw is caught into {@see faults} and the hook stays installed.
     * One per scheduler.
     *
     * @param \Closure(): void $callback
     *
     * @throws IdleRefused when `$afterNs` is below 1 or a hook is already installed
     */
    public function onIdle(int $afterNs, \Closure $callback): void
    {
        if ($afterNs < 1) {
            throw IdleRefused::thresholdNs($afterNs);
        }
        if ($this->idle !== null) {
            throw IdleRefused::alreadyInstalled();
        }
        $this->idle = ['afterNs' => $afterNs, 'callback' => $callback];
    }

    /** Whether a signal watch is live on this scheduler. */
    public function isWatchingSignals(): bool
    {
        return $this->signalWatch !== null;
    }

    /** Drive fibers to completion. Call once from the main context. */
    public function run(): void
    {
        $previous = self::$current;
        self::$current = $this;
        try {
            while ($this->ready !== [] || $this->parkedCount() > 0) {
                /** A fiber about to step ends the open idle period. */
                if ($this->ready !== []) {
                    $this->idleDue = null;
                    $this->idleFired = false;
                }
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
     * wait are caught by step (1) on the next turn. A live signal watch joins every
     * reactor wait, and turns a timer-only wait into one, so a signal frame ends the
     * wait at once. While a fiber is parked by {@see parkHold} the live watch also makes
     * the wait unbounded when nothing else is due: the reactor blocks until a frame
     * arrives or the soonest timer or deadline is due, never on a timer of its own. An
     * installed idle hook bounds the poll, sleep, and virtual jump by its due point as
     * well, and fires once that point is reached; it never turns the deadlock branch
     * into a wait. Under the deterministic clock a wait with an fd parked
     * goes through {@see waitDeterministic}.
     */
    private function waitForEvents(): void
    {
        if ($this->wakeCancelled()) {
            return;
        }

        $this->waits++;
        $wake = $this->nextWakeNs();
        $signalWait = $this->signalWatch !== null && !$this->deterministic && ($wake !== null || $this->holds !== []);
        $idleDue = $this->idle === null ? null : $this->openIdlePeriod($this->idle['afterNs']);
        $bound = $idleDue !== null && ($wake === null || $idleDue < $wake) ? $idleDue : $wake;

        if ($this->deterministic && $this->fdParks !== []) {
            $this->waitDeterministic($bound, $idleDue);

            return;
        }

        if ($this->fdParks !== [] || $signalWait) {
            $timeoutNs = $bound === null ? null : max(0, $bound - $this->now());
            $this->serveEvents($this->reactor->poll($timeoutNs));
            $this->fireDueTimers($this->now());
            $this->fireIdleWhenDue($idleDue);

            return;
        }

        /**
         * A timer due, or a deadline on a timer/blocked-parked fiber to wait for.
         * (A pure deadline fires nothing here; step (1) releases it next turn.)
         */
        if ($bound !== null && $wake !== null) {
            if ($this->deterministic) {
                $this->pollSignalWatchNow();
                $this->virtualNs = $bound;
            } else {
                /**
                 * A blind `usleep` bounded by the soonest timer/deadline. Correct
                 * because this branch is reached only with no fd parked and no signal
                 * watch live, so nothing the loop consumes can end the wait early. A
                 * signal handler running on this thread can: `usleep` then returns
                 * early, only the timers already due fire, and the loop waits again
                 * for the rest.
                 */
                $waitUs = intdiv($bound - $this->now(), 1_000);
                if ($waitUs > 0) {
                    usleep($waitUs);
                }
            }
            $this->fireDueTimers($this->now());
            $this->fireIdleWhenDue($idleDue);

            return;
        }

        /**
         * Nothing ready, no timer, no fd, no deadline anywhere — only blocked fibers
         * that nothing can ever wake. That is a deadlock; fault them all so the tree
         * drains through the normal HostFault teardown instead of hanging. A signal
         * watch does not make it wakeable: waiting on it would turn the deadlock into a
         * hang only a signal ends. A frame already waiting on it is read first, so a
         * signal delivered before the deadlock releases the fibers with its cause. A
         * hold that reaches here has no wake source either (no live watch on the real
         * clock): it faults as `hold_unwakeable`, the same way.
         */
        if ($this->blocked->count() > 0 || $this->holds !== []) {
            $this->pollSignalWatchNow();
            if ($this->wakeCancelled()) {
                return;
            }
            $this->faultDeadlocked();
            $this->faultHolds();
        }
    }

    /**
     * The deterministic wait with an fd parked. The clock moves only here, and the loop
     * reaches here only once no fiber is ready, so a runnable fiber always runs before
     * virtual time advances.
     *
     * (1) A zero-timeout poll serves whatever is already readable or writable; ready I/O
     * comes before any timer. (2) With nothing served, every parked handle released
     * ({@see holdClock}), and a wake or idle point ahead, virtual time jumps to it and what
     * is due fires. (3) Otherwise a parked handle holds the clock: the poll waits in real
     * time for input, bounded by the distance to the next wake and, while a handle holds
     * the clock explicitly, by what is left of {@see $heldClockLimitNs}. That limit runs on
     * the real monotonic clock from the first wait with an explicit hold parked and resets
     * whenever I/O is served; once it is reached, every fiber parked on an explicitly held
     * handle resumes with `ReactorFault`.
     */
    private function waitDeterministic(?int $bound, ?int $idleDue): void
    {
        if ($this->serveEvents($this->reactor->poll(0)) > 0) {
            $this->heldSinceNs = null;
            $this->fireDueTimers($this->now());
            $this->fireIdleWhenDue($idleDue);

            return;
        }

        if ($bound !== null && $this->everyParkReleased()) {
            $this->heldSinceNs = null;
            $this->virtualNs = max($this->virtualNs, $bound);
            $this->fireDueTimers($this->now());
            $this->fireIdleWhenDue($idleDue);

            return;
        }

        $timeoutNs = $bound === null ? null : max(0, $bound - $this->now());
        $heldLeftNs = $this->heldLimitLeftNs();
        if ($heldLeftNs !== null) {
            $timeoutNs = $timeoutNs === null ? $heldLeftNs : min($timeoutNs, $heldLeftNs);
        }
        if ($this->serveEvents($this->reactor->poll($timeoutNs)) > 0) {
            $this->heldSinceNs = null;
        } else {
            $this->faultStuckHolds();
        }
        $this->fireDueTimers($this->now());
        $this->fireIdleWhenDue($idleDue);
    }

    /** Whether every handle with a fiber parked on it has released the clock. */
    private function everyParkReleased(): bool
    {
        return array_all(
            array_keys($this->fdParks),
            fn (int $handle): bool => ($this->clockHolds[$handle] ?? null) === false,
        );
    }

    /** Whether any handle with a fiber parked on it holds the clock explicitly. */
    private function explicitHoldParked(): bool
    {
        return array_any(array_keys($this->fdParks), $this->holdsExplicitly(...));
    }

    /** Whether `$handle` holds the clock explicitly; an untracked handle never does. */
    private function holdsExplicitly(int $handle): bool
    {
        return $this->clockHolds[$handle] ?? false;
    }

    /**
     * The real nanoseconds left before an explicit hold reaches its limit, opening the
     * limit's window now when none is open; null, with the window closed, while no
     * explicitly held handle is parked.
     */
    private function heldLimitLeftNs(): ?int
    {
        if (!$this->explicitHoldParked()) {
            $this->heldSinceNs = null;

            return null;
        }
        $now = Clock::nowNs();
        $this->heldSinceNs ??= $now;

        return max(0, $this->heldClockLimitNs - ($now - $this->heldSinceNs));
    }

    /**
     * Once the open window reached {@see $heldClockLimitNs}, resume every fiber parked on
     * an explicitly held handle with `ReactorFault` and close the window.
     */
    private function faultStuckHolds(): void
    {
        if ($this->heldSinceNs === null || Clock::nowNs() - $this->heldSinceNs < $this->heldClockLimitNs) {
            return;
        }
        $this->heldSinceNs = null;
        $limit = sprintf('%g', $this->heldClockLimitNs / 1_000_000_000);
        foreach ($this->fdParks as $handle => $park) {
            if (!$this->holdsExplicitly($handle)) {
                continue;
            }
            unset($this->fdParks[$handle]);
            $this->reactor->disarm($handle);
            $this->ready[] = [$park['fiber'], new ReactorFault("duplex held the virtual clock for {$limit} s without input")];
        }
    }

    /**
     * Resume each parked fiber whose armed interest one of `$events` readied, and hand a
     * readable signal-watch event to the watch. Returns how many parked fibers resumed.
     *
     * @param iterable<array{handle: int, readable: bool, writable: bool}> $events
     */
    private function serveEvents(iterable $events): int
    {
        $served = 0;
        foreach ($events as $event) {
            $handle = $event['handle'];
            if ($this->signalWatch !== null && $handle === $this->signalWatch['handle']) {
                if ($event['readable']) {
                    $this->serviceSignalWatch();
                }
                continue;
            }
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
            $served++;
        }

        return $served;
    }

    /**
     * The due point of the open idle period, opening one at `now() + $afterNs` when none is
     * open; null once the period's callback fired.
     */
    private function openIdlePeriod(int $afterNs): ?int
    {
        if ($this->idleFired) {
            return null;
        }
        if ($this->idleDue === null) {
            $this->idleDue = $this->deadlineAfter($afterNs, 'an idle callback');
        }

        return $this->idleDue;
    }

    /**
     * Run the idle callback when the open period reached `$idleDue`, once: the period's due
     * point is marked fired before the call, so it cannot fire again until a fiber steps.
     * The call is on the loop, outside every fiber; a throw, including the one a park raises
     * there, is recorded in {@see faults}.
     */
    private function fireIdleWhenDue(?int $idleDue): void
    {
        if ($idleDue === null || $this->idle === null || $this->now() < $idleDue) {
            return;
        }
        $this->idleFired = true;
        try {
            ($this->idle['callback'])();
        } catch (\Throwable $fault) {
            $this->faults[] = $fault;
        }
    }

    /** Remove the idle hook after its deadline computation refuses. @internal */
    public function disableIdle(): void
    {
        $this->idle = null;
        $this->idleDue = null;
        $this->idleFired = false;
    }

    /** Read a signal frame already waiting on the watch, without blocking. */
    private function pollSignalWatchNow(): void
    {
        if ($this->signalWatch === null) {
            return;
        }
        foreach ($this->reactor->poll(0) as $event) {
            if ($this->signalWatch !== null && $event['handle'] === $this->signalWatch['handle'] && $event['readable']) {
                $this->serviceSignalWatch();
            }
        }
    }

    /**
     * Read what the signal handle has ready and hand each complete signal frame's cause to
     * the watch callback. An end of stream, or a length prefix no frame can have, ends the
     * watch and closes the handle. Returns whether a `subscribed` frame was among them.
     *
     * @phpstan-impure
     */
    private function serviceSignalWatch(): bool
    {
        if ($this->signalWatch === null) {
            return false;
        }
        $chunk = $this->reactor->read($this->signalWatch['handle'], self::SIGNAL_READ);
        if ($chunk === '') {
            $this->unwatchSignals();

            return false;
        }
        $this->signalWatch['buffer'] .= $chunk;
        $onSignal = $this->signalWatch['onSignal'];
        $causes = [];
        $subscribed = false;
        try {
            while (($body = Frame::tryTake($this->signalWatch['buffer'])) !== null) {
                $frame = json_decode($body, true);
                if (!is_array($frame)) {
                    continue;
                }
                $subscribed = $subscribed || ($frame['kind'] ?? null) === 'subscribed';
                $cause = self::signalCause($frame);
                if ($cause !== null) {
                    $causes[] = $cause;
                }
            }
        } catch (ReactorFault) {
            $this->unwatchSignals();
        }
        foreach ($causes as $cause) {
            $onSignal($cause);
        }

        return $subscribed;
    }

    /**
     * The cause a decoded signal frame names, or null for any other frame.
     *
     * @param array<mixed> $frame
     */
    private static function signalCause(array $frame): ?CancelCause
    {
        if (($frame['kind'] ?? null) !== 'signal') {
            return null;
        }

        return match ($frame['signal'] ?? null) {
            'interrupt' => CancelCause::Interrupt,
            'terminate' => CancelCause::Terminate,
            default => null,
        };
    }

    /** Resume every held fiber with `SchedulerFault('hold_unwakeable')`: nothing can cancel it. */
    private function faultHolds(): void
    {
        $holds = $this->holds;
        $this->holds = [];
        foreach ($holds as $hold) {
            $this->ready[] = [$hold['fiber'], new SchedulerFault('hold_unwakeable')];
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

        /**
         * A hold ends when the context it holds on is cancelled, or when the context its
         * fiber runs under is (a deadline or cancel on the unit that holds).
         */
        $held = [];
        foreach ($this->holds as $hold) {
            $cancelled = $hold['context']->cancelled()
                ? $hold['context']
                : $this->cancelledContextOf($hold['fiber']);
            if ($cancelled === null) {
                $held[] = $hold;

                continue;
            }
            $this->ready[] = [$hold['fiber'], $this->cancelSignalFor($cancelled)];
            $woke = true;
        }
        $this->holds = $held;

        return $woke;
    }

    /**
     * The context `$fiber` runs under when it is cancelled, else null.
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    private function cancelledContextOf(\Fiber $fiber): ?Context
    {
        $context = $this->contextOf($fiber);

        return $context !== null && $context->cancelled() ? $context : null;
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
        foreach ($this->holds as $hold) {
            $consider($hold['context']->deadlineAt());
            $consider($this->contextOf($hold['fiber'])?->deadlineAt());
        }

        return $wake;
    }

    /** How many fibers are parked across all four registries (loop-liveness predicate). */
    private function parkedCount(): int
    {
        return count($this->timers) + count($this->fdParks) + $this->blocked->count() + count($this->holds);
    }

    /** @return list<\Throwable> defects caught (a consumer's Frame classifies; scheduler safety only) */
    public function faults(): array
    {
        return $this->faults;
    }

    /**
     * Start or resume one fiber. A scheduled fiber suspends only by parking, so every resume
     * here is a wake, counted on the fiber's binding; the start is not.
     *
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    private function step(\Fiber $fiber, mixed $value): void
    {
        try {
            if (!$fiber->isStarted()) {
                $fiber->start();
            } elseif ($fiber->isSuspended()) {
                $binding = $this->contexts[$fiber] ?? null;
                if ($binding !== null) {
                    $binding->wakes++;
                }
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
