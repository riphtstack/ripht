<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Time;

/**
 * Opens a named duplex endpoint from whichever scope runs it, completes the endpoint's
 * config handshake (one config frame out, `RDY` back), closes the channel, and waits for
 * the endpoint's cleanup marker (the far side saw EOF). The same unit runs unchanged in
 * the root scope, a child scope, and a `ripht_process_run` fork child, so the three
 * results differ only in where it ran.
 *
 * A refused open surfaces as the {@see \Ripht\Native\ReactorFault} that `Duplex::open`
 * throws, which a child scope or a fork child reports as a `HostFault` completion.
 */
class OpensEndpoint implements Runnable
{
    private const float TIMEOUT_S = 5.0;

    public function __construct(
        private(set) string $endpoint,
        private(set) string $markerPath,
    ) {}

    /** @return array{ready: bool, closed: bool, pid: int} */
    public function __invoke(Context $context): array
    {
        $received = [];
        $duplex = Duplex::open($context, $this->endpoint, Policy::lossless());
        $duplex->onEvent(static function (string $frame) use (&$received): void {
            $received[] = $frame;
        });
        $duplex->emit("events=0 drain_us=0 marker={$this->markerPath}");

        $ready = self::waitUntil(static function () use (&$received): bool {
            return in_array('RDY', $received, true);
        });

        $duplex->close();

        $markerPath = $this->markerPath;
        $closed = self::waitUntil(static fn (): bool => file_exists($markerPath));

        return ['ready' => $ready, 'closed' => $closed, 'pid' => getmypid() ?: 0];
    }

    /**
     * Bounded cooperative wait: parks through `Time::sleep` until `$condition` holds or the
     * timeout passes. `$condition` must read live state, so a captured array is captured by
     * reference.
     */
    private static function waitUntil(callable $condition): bool
    {
        $deadline = microtime(true) + self::TIMEOUT_S;
        while (microtime(true) < $deadline) {
            if ($condition() === true) {
                return true;
            }
            Time::sleep(0.002);
        }

        return $condition() === true;
    }
}
