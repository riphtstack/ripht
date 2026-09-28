<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Spinner as SpinnerElement;
use Ripht\Contract\Context;
use Ripht\Time;

/**
 * A spinner that animates WHILE a piece of work runs — not a prompt (it returns the work's result, not
 * a user choice). It shows the reactor-native split at its cleanest: the animation is a fiber under a
 * child scope that bumps a frame number and re-emits on a frame clock, running CONCURRENTLY with the
 * work; when the work settles, the scope is cancelled (cancel cascade) and the animation stops. The
 * engine owns the frame glyph set; PHP only advances the index.
 *
 * The frame clock is the sanctioned cadence exception to "wait on events, never poll" — it is display
 * cadence, not readiness polling, and it is bounded to the work's lifetime by the scope.
 */
final class Spinner
{
    /** Seconds between frames (~12 fps). */
    private const float FRAME_INTERVAL = 0.08;

    public function __construct(private readonly Console $console) {}

    public static function fromEnv(mixed $carried): self
    {
        if (!$carried instanceof Console) {
            throw ConsoleFault::noConsole();
        }

        return new self($carried);
    }

    /**
     * Run `$work` while spinning `$message`; returns the work's value. The spinner stops (and the line
     * clears) on every exit — return, cancel, or fault.
     *
     * @template T
     *
     * @param callable(Context): T $work
     *
     * @return T
     */
    public function run(Context $ctx, string $message, callable $work): mixed
    {
        $animation = $ctx->child();
        $animation->spawn(function (Context $scope) use ($message): void {
            $frame = 0;
            while (!$scope->cancelled()) {
                $this->console->render(new SpinnerElement($message, $frame));
                $frame++;
                // Parks the animation fiber; released promptly when the scope is cancelled.
                Time::sleep(self::FRAME_INTERVAL);
            }
        });

        try {
            return $work($ctx);
        } finally {
            $animation->cancel();
            $this->console->clear();
        }
    }
}
