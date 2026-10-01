<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Console\Contract\Inbound;
use Ripht\Console\Native\ConsoleFault;

/**
 * Classifies each inbound session body into an {@see Inbound} value. Pure: no runtime, no terminal.
 *
 * It runs inside the duplex's event handler, where a throw tears the duplex down, so a malformed body
 * is counted and returned as a {@see BadFrame} instead of thrown. Only {@see ConsoleFault} is caught:
 * that is how {@see SessionWire::decode()} reports a bad body, and anything else is a bug that must
 * surface.
 */
final class SessionProtocol
{
    private int $badFrames = 0;

    public function receive(string $frame): Inbound
    {
        try {
            $decoded = SessionWire::decode($frame);
        } catch (ConsoleFault $fault) {
            $this->badFrames++;

            return new BadFrame($fault->getMessage());
        }

        return match (true) {
            $decoded instanceof Ready => new ReadyFrame(),
            $decoded instanceof Refusal => new RefusedFrame($decoded),
            $decoded instanceof CapturedFrame => $decoded,
            default => new EventFrame($decoded),
        };
    }

    /** How many bodies failed to decode since this protocol was created. */
    public function badFrames(): int
    {
        return $this->badFrames;
    }
}
