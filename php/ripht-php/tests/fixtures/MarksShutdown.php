<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Time;

/**
 * Records its pid, registers a shutdown function that writes the marker file, then sleeps
 * `$seconds` and returns. A child that ends by a hard exit never runs PHP shutdown, so the
 * marker file stays empty whether the parent killed it mid-sleep or it replied first.
 */
final readonly class MarksShutdown implements Runnable
{
    public function __construct(
        public string $pidFile,
        public string $markerFile,
        public float $seconds,
    ) {}

    public function __invoke(Context $context): int
    {
        $markerFile = $this->markerFile;
        register_shutdown_function(static function () use ($markerFile): void {
            file_put_contents($markerFile, 'shutdown');
        });
        file_put_contents($this->pidFile, (string) (getmypid() ?: 0));
        Time::sleep($this->seconds);

        return 7;
    }
}
