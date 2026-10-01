<?php

declare(strict_types=1);

namespace Ripht\Console\Native;

use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\Refusal;
use Ripht\Console\Session\SessionWire;

/**
 * A fault at the terminal/native boundary — no `Console` capability in the scope, a raw-mode failure,
 * a render-intent the engine refused. Distinct from a unit throwing: a consumer routes it the way it
 * routes a `HostFault`, not as a prompt's own outcome.
 */
final class ConsoleFault extends \RuntimeException
{
    /** No `Console` was carried into the scope a prompt was dispatched in. */
    public static function noConsole(): self
    {
        return new self(
            'no Console capability in scope; dispatch the prompt where a Console is carried '
            . '(e.g. $ctx->withCarried($env)) or pass one to fromEnv()',
        );
    }

    /** The compiled render engine is missing from the package's `bin/`. */
    public static function rendererUnavailable(): self
    {
        return new self(
            'the render engine bin/ripht-console-render is missing; build it by running '
            . '`cargo xtask php-runtime` from the Ripht repository root',
        );
    }

    /** The render engine exited non-zero — a drawing it could not complete. */
    public static function rendererFailed(int $status): self
    {
        return new self("the render engine exited with status {$status}");
    }

    /** A render body past the console frame cap — refused here, before it reaches the session. */
    public static function frameTooLarge(int $bytes): self
    {
        return new self(sprintf(
            'render body is %d bytes; the console session frame cap is %d bytes',
            $bytes,
            SessionWire::MAX_FRAME,
        ));
    }

    /** Markup given to {@see \Ripht\Console\Render\Text::markup()} that does not parse. */
    public static function badMarkup(string $reason): self
    {
        return new self("console text markup: {$reason}");
    }

    /**
     * An inbound session body that is not a frame this side understands. `$reason` names fields only,
     * never a value from the frame, the same discipline as the Rust decoder's refusal detail.
     */
    public static function badFrame(string $reason): self
    {
        return new self("malformed console session frame: {$reason}");
    }

    /**
     * The handler ended the session with a refusal frame. Names the refusal's code token and its
     * detail, which the handler bounds and never builds from frame content.
     */
    public static function refused(Refusal $refusal): self
    {
        return new self("the console session was refused: {$refusal->code->value} ({$refusal->detail})");
    }

    /** The session is closed: the handler ended it without a refusal frame, or PHP closed it. */
    public static function closed(): self
    {
        return new self('the console session is closed');
    }

    /** The session's channel broke: `$cause` is what ended it (a held virtual clock, a reactor refusal). */
    public static function broken(\Throwable $cause): self
    {
        return new self('the console session ended: ' . $cause->getMessage(), 0, $cause);
    }

    /**
     * PHP stopped draining terminal events: the event channel was full, so the session was closed
     * rather than drop an event.
     */
    public static function overflow(): self
    {
        return new self(sprintf(
            'the console event channel filled (%d events) because PHP stopped reading it; the session was closed',
            DuplexConsole::EVENT_CAPACITY,
        ));
    }

    /** Script output past the session's output hold was dropped rather than held. */
    public static function outputOverflow(int $dropped): self
    {
        return new self("{$dropped} bytes of script output were dropped while a console session was open");
    }
}
