<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Theme\Brand;
use Ripht\Contract\Channel;
use Ripht\Contract\Context;

/**
 * One part of a console session's frame: a slot holding the element this region shows, and a channel
 * for the terminal events routed to it. A session draws every region's slot, in creation order, as
 * one frame, so components running side by side never overwrite each other.
 *
 * ```text
 * render / clear  -> set or empty this slot     the session emits the composed frame
 * events          -> this region's channel      and this region takes focus
 * close           -> slot gone, focus popped    a fiber parked on the channel wakes with ChannelClosed
 * ```
 *
 * Key events go to the focused region only: the one that subscribed last and is still open. Resize
 * events go to every region that has subscribed. {@see self::clear()} keeps focus, since a prompt that
 * returns leaves its last frame up; {@see self::close()} gives focus back to the previous subscriber.
 */
final class Region implements Console
{
    private ?Element $slot = null;

    private bool $closed = false;

    private bool $subscribed = false;

    /**
     * @internal made by {@see DuplexConsole::region()} and by the session for its default region
     *
     * @param Channel<TerminalEvent> $events
     */
    public function __construct(
        private readonly DuplexConsole $session,
        private readonly Channel $events,
    ) {
    }

    /**
     * This region's event channel; subscribing makes this region the focused one. `$ctx` is unused:
     * the channel belongs to the session's scope.
     *
     * @return Channel<TerminalEvent>
     */
    public function events(Context $ctx): Channel
    {
        $this->guard();
        $this->subscribed = true;
        $this->session->focus($this);

        return $this->events;
    }

    /**
     * Shows `$element` in this region. A frame that comes out identical to the last one sent is
     * dropped by the session, after encoding: comparing the encoded body is cheaper than comparing
     * two equal element trees, whose lists a prompt rebuilds on every view.
     */
    public function render(Element $element): void
    {
        $this->guard();
        $this->slot = $element;
        $this->session->compose();
    }

    public function clear(): void
    {
        $this->guard();
        if ($this->slot === null) {
            return;
        }
        $this->slot = null;
        $this->session->compose();
    }

    public function flush(): void
    {
        $this->guard();
        $this->session->flush();
    }

    public function brand(): Brand
    {
        $this->guard();

        return $this->session->brand();
    }

    /**
     * Removes this region from the frame and from focus, and closes its channel; idempotent. A fiber
     * parked on the channel wakes with `ChannelClosed`. Every call after this throws
     * {@see ConsoleFault::closed()}.
     */
    public function close(): void
    {
        if ($this->closed) {
            return;
        }
        $this->closed = true;
        $shown = $this->slot !== null;
        $this->slot = null;
        $this->events->close();
        $this->session->dismiss($this, $shown);
    }

    /** @internal the element this region shows, or null when it shows nothing */
    public function slot(): ?Element
    {
        return $this->slot;
    }

    /** @internal whether resize events are routed here */
    public function subscribed(): bool
    {
        return $this->subscribed;
    }

    /**
     * @internal routes one event into this region's channel
     *
     * @return bool false when the channel is full
     */
    public function offer(TerminalEvent $event): bool
    {
        return $this->closed || $this->events->offer($event);
    }

    /** @internal closes the channel when the session ends, without touching the frame */
    public function end(): void
    {
        $this->closed = true;
        $this->events->close();
    }

    private function guard(): void
    {
        $this->session->guard();
        if ($this->closed) {
            throw ConsoleFault::closed();
        }
    }
}
