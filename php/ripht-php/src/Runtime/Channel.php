<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Channel\ChannelClosed;
use Ripht\Channel\SelectResult;
use Ripht\Channel\SendOnClosed;
use Ripht\Contract\Channel as ChannelContract;

/**
 * A bounded, backpressuring, cancellation-aware, select-able fiber-to-fiber channel
 * — a SCHEDULER construct (no native): an in-memory FIFO buffer plus fiber park/
 * resume. A `send` hands a value straight to a waiting receiver, else buffers it,
 * else PARKS (backpressure); a `receive` takes a buffered value (admitting a parked
 * sender into the freed slot), else rendezvous with a parked sender (covering a
 * capacity-0 channel), else PARKS. Every park is interruptible: a cancelled context
 * releases it as an event, never a hang.
 *
 * Same-scheduler only in v1 (a channel spanning a `runProcess` fork is reserved —
 * it would need a socketpair transport).
 *
 * @template T
 *
 * @implements ChannelContract<T>
 */
final class Channel implements ChannelContract
{
    /** @var \SplQueue<mixed> buffered values, FIFO */
    private \SplQueue $buffer;

    private bool $closed = false;

    /** The value `closeWith` left for receivers after the buffer, until one takes it. */
    private ?Delivered $last = null;

    /** @var list<array{fiber: \Fiber<mixed, mixed, mixed, mixed>, select: ?SelectState}> parked receivers, FIFO */
    private array $receivers = [];

    /** @var list<array{fiber: \Fiber<mixed, mixed, mixed, mixed>, value: mixed}> parked senders, FIFO */
    private array $senders = [];

    /** Rotates the select scan start for fairness across channels. */
    private static int $rotor = 0;

    public function __construct(
        private readonly Scheduler $scheduler,
        private readonly int $capacity,
    ) {
        $this->buffer = new \SplQueue();
    }

    public function send(mixed $value): void
    {
        if ($this->closed) {
            throw new SendOnClosed('send on a closed channel');
        }
        /** A waiting receiver takes the value directly — no buffering. */
        if ($this->deliverToReceiver(new Delivered($value), $value)) {
            return;
        }
        if ($this->buffer->count() < $this->capacity) {
            $this->buffer->enqueue($value);

            return;
        }

        /** Backpressure: park the sender holding its value until a receiver takes it. */
        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('Channel::send must run inside a scheduled fiber');
        $this->senders[] = ['fiber' => $fiber, 'value' => $value];
        $payload = $this->scheduler->parkBlocked(function () use ($fiber): void {
            $this->senders = array_values(array_filter($this->senders, static fn (array $s): bool => $s['fiber'] !== $fiber));
        });
        if ($payload instanceof Closed) {
            throw new SendOnClosed('channel closed while sending');
        }
    }

    public function offer(mixed $value): bool
    {
        /** A closed sink DROPS rather than fault the producer — a vanished consumer never throws here. */
        if ($this->closed) {
            return false;
        }
        /** A waiting receiver takes the value directly — no buffering (covers capacity 0). */
        if ($this->deliverToReceiver(new Delivered($value), $value)) {
            return true;
        }
        if ($this->buffer->count() < $this->capacity) {
            $this->buffer->enqueue($value);

            return true;
        }

        /** Full with no waiting receiver: DROP and report it — never park, never throw. */
        return false;
    }

    public function receive(): mixed
    {
        if (!$this->buffer->isEmpty()) {
            $value = $this->buffer->dequeue();
            /** A freed slot lets a parked sender in. */
            $this->admitNextSender();
            return $value;
        }

        /** Buffer empty: rendezvous with a live parked sender (covers capacity 0). */
        $rendezvous = $this->takeFromSender();
        if ($rendezvous !== null) {
            return $rendezvous['value'];
        }

        if ($this->closed) {
            $last = $this->takeLast();
            if ($last !== null) {
                return $last->value;
            }

            throw new ChannelClosed('receive on a closed, drained channel');
        }

        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('Channel::receive must run inside a scheduled fiber');
        $this->receivers[] = ['fiber' => $fiber, 'select' => null];
        $payload = $this->scheduler->parkBlocked(function () use ($fiber): void {
            $this->receivers = array_values(array_filter($this->receivers, static fn (array $r): bool => $r['fiber'] !== $fiber));
        });
        if ($payload instanceof Delivered) {
            return $payload->value;
        }

        throw new ChannelClosed('receive on a closed, drained channel');
    }

    public function close(): void
    {
        /** Idempotent: closing an already-closed channel is a no-op. */
        if ($this->closed) {
            return;
        }
        $this->closed = true;

        foreach ($this->receivers as $receiver) {
            if ($this->scheduler->isFiberCancelled($receiver['fiber'])) {
                continue;
            }
            if ($receiver['select'] instanceof SelectState) {
                if ($receiver['select']->claim()) {
                    $receiver['select']->detachAll();
                    $this->scheduler->resumeBlocked($receiver['fiber'], new SelectResult($this, null, true));
                }

                continue;
            }
            $this->scheduler->resumeBlocked($receiver['fiber'], new Closed());
        }
        $this->receivers = [];

        foreach ($this->senders as $sender) {
            if (!$this->scheduler->isFiberCancelled($sender['fiber'])) {
                $this->scheduler->resumeBlocked($sender['fiber'], new Closed());
            }
        }
        $this->senders = [];
    }

    public function closeWith(mixed $last): bool
    {
        if ($this->closed) {
            return false;
        }
        /** With the buffer empty, a parked receiver takes `$last` now; otherwise it waits behind the buffer. */
        $delivered = new Delivered($last);
        if (!$this->buffer->isEmpty() || !$this->deliverToReceiver($delivered, $last)) {
            $this->last = $delivered;
        }
        $this->close();

        return true;
    }

    public function isClosed(): bool
    {
        return $this->closed;
    }

    /**
     * `select` across channels: return the first ready one immediately (rotating the
     * scan start for fairness), else register on all and park until one delivers.
     *
     * @param list<self<mixed>> $channels
     */
    public static function select(array $channels, Scheduler $scheduler): SelectResult
    {
        $count = count($channels);
        if ($count === 0) {
            throw new \LogicException('Context::select needs at least one channel');
        }

        $start = self::$rotor++ % $count;
        for ($i = 0; $i < $count; $i++) {
            $ready = $channels[($start + $i) % $count]->pollReady();
            if ($ready !== null) {
                return $ready;
            }
        }

        $fiber = \Fiber::getCurrent()
            ?? throw new \LogicException('Context::select must run inside a scheduled fiber');
        $state = new SelectState($channels);
        foreach ($channels as $channel) {
            $channel->registerSelect($fiber, $state);
        }
        $payload = $scheduler->parkBlocked(static fn () => $state->detachAll());
        if ($payload instanceof SelectResult) {
            return $payload;
        }

        throw new \LogicException('select resumed without a result');
    }

    /** Non-blocking peek for `select`: take a ready value/close, or null if this channel would block. */
    private function pollReady(): ?SelectResult
    {
        if (!$this->buffer->isEmpty()) {
            $value = $this->buffer->dequeue();
            $this->admitNextSender();

            return new SelectResult($this, $value, false);
        }
        $rendezvous = $this->takeFromSender();
        if ($rendezvous !== null) {
            return new SelectResult($this, $rendezvous['value'], false);
        }
        if ($this->closed) {
            $last = $this->takeLast();

            return $last === null ? new SelectResult($this, null, true) : new SelectResult($this, $last->value, false);
        }

        return null;
    }

    /** The value `closeWith` left, handed out once; null when there is none or it was taken. */
    private function takeLast(): ?Delivered
    {
        $last = $this->last;
        $this->last = null;

        return $last;
    }

    /**
     * @param \Fiber<mixed, mixed, mixed, mixed> $fiber
     */
    private function registerSelect(\Fiber $fiber, SelectState $state): void
    {
        $this->receivers[] = ['fiber' => $fiber, 'select' => $state];
    }

    /** Remove a select's waiter entry (called by SelectState::detachAll on the winning/cancel path). */
    public function detachSelect(SelectState $state): void
    {
        $this->receivers = array_values(array_filter(
            $this->receivers,
            static fn (array $r): bool => $r['select'] !== $state,
        ));
    }

    /**
     * Deliver to the next LIVE waiting receiver (plain or select). Returns true when
     * one took the value. A cancelled or already-claimed waiter is skipped (left for
     * `wakeCancelled`), never handed the value.
     */
    private function deliverToReceiver(Delivered $delivered, mixed $rawValue): bool
    {
        while ($this->receivers !== []) {
            $receiver = array_shift($this->receivers);
            if ($this->scheduler->isFiberCancelled($receiver['fiber'])) {
                continue;
            }
            if ($receiver['select'] instanceof SelectState) {
                if (!$receiver['select']->claim()) {
                    /** Another channel already won this select. */
                    continue;
                }
                $receiver['select']->detachAll();
                $this->scheduler->resumeBlocked($receiver['fiber'], new SelectResult($this, $rawValue, false));

                return true;
            }
            $this->scheduler->resumeBlocked($receiver['fiber'], $delivered);

            return true;
        }

        return false;
    }

    /** After a buffer slot frees, move the next live parked sender's value into the buffer and ack it. */
    private function admitNextSender(): void
    {
        while ($this->senders !== []) {
            $sender = array_shift($this->senders);
            if ($this->scheduler->isFiberCancelled($sender['fiber'])) {
                continue;
            }
            $this->buffer->enqueue($sender['value']);
            $this->scheduler->resumeBlocked($sender['fiber'], new Delivered());

            return;
        }
    }

    /**
     * Rendezvous: hand the next live parked sender's value directly to a receiver
     * (no buffering) and ack the sender. Returns the value, or null if none.
     *
     * @return array{value: mixed}|null
     */
    private function takeFromSender(): ?array
    {
        while ($this->senders !== []) {
            $sender = array_shift($this->senders);
            if ($this->scheduler->isFiberCancelled($sender['fiber'])) {
                continue;
            }
            $this->scheduler->resumeBlocked($sender['fiber'], new Delivered());

            return ['value' => $sender['value']];
        }

        return null;
    }
}
