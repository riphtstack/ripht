<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Channel\ChannelClosed;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Console\Theme\Brand;
use Ripht\Contract\Context;

/**
 * A console session that draws on no terminal: the Rust handler lays out and renders exactly as it
 * does for a terminal, and sends each frame back as plain text when asked. A screen under test runs
 * against {@see self::console()}, the same {@see DuplexConsole} it gets live, while the test drives it:
 *
 * ```text
 * press(key)        -> the handler -> the key event, `seq` = the press's id   the screen reads it
 * resize(c, r)      -> the handler -> a resize event, `seq` = the id; the next frame is laid out at c x r
 * frame()           -> flush{id}   -> the text of everything rendered before it
 * ```
 *
 * Everything reaches the handler in the order it was sent, and nothing is drawn on a clock, so a test
 * waits on ids, never on time. Frames have no color and ASCII glyphs, and no environment is read.
 *
 * A frame is ordered after the press, not after the screen has handled it: the handler answers a flush
 * as soon as it has echoed the key. So the test takes the key (or resize) from `console()->events()`
 * itself and hands it to the screen, letting the screen render, before it calls {@see self::frame()}. A
 * frame taken inside the console's `batch()` shows the state from before the batch.
 *
 * Under the deterministic runtime the session holds the virtual clock only while a reply is owed: through
 * the open and the close, and while a press, resize or frame awaits its answer. Otherwise a test's sleeps
 * and timers advance virtually past an open session.
 */
final class Capture
{
    private int $sent = 0;

    private function __construct(
        private readonly DuplexConsole $console,
    ) {
    }

    /**
     * Opens a capture session `$columns` by `$rows`, each from 1 to
     * {@see SessionWire::MAX_CAPTURE_SIZE}, and returns once the handler is ready.
     */
    public static function open(Context $ctx, int $columns, int $rows, ?Brand $brand = null): self
    {
        return new self(DuplexConsole::capture($ctx, $columns, $rows, $brand));
    }

    /**
     * Runs `$work` with an open capture session and closes it on every exit path.
     *
     * @template T
     * @param callable(Context, self): T $work
     * @return T
     */
    public static function session(Context $ctx, int $columns, int $rows, ?Brand $brand, callable $work): mixed
    {
        $capture = self::open($ctx, $columns, $rows, $brand);
        try {
            $result = $work($ctx, $capture);
        } catch (\Throwable $fault) {
            try {
                $capture->close();
            } catch (\Throwable) {
            }

            throw $fault;
        }
        $capture->close();

        return $result;
    }

    /** The console the screen under test renders to and reads events from. */
    public function console(): DuplexConsole
    {
        return $this->console;
    }

    /** Sends `$key` through the session; it comes back on the console's events with `seq` = the id returned. */
    public function press(KeyEvent $key): int
    {
        $id = ++$this->sent;
        $body = SessionWire::press($id, $key);
        $this->console->owe();
        $this->console->control($body);

        return $id;
    }

    /** Resizes the session; a resize event with `seq` = the id returned reaches the console's events. */
    public function resize(int $columns, int $rows): int
    {
        $id = ++$this->sent;
        $body = SessionWire::resize($id, $columns, $rows);
        $this->console->owe();
        $this->console->control($body);

        return $id;
    }

    /**
     * The text of the frame showing everything rendered so far. Throws the session's
     * {@see ConsoleFault} when it ends before the frame arrives.
     */
    public function frame(): string
    {
        $id = ++$this->sent;
        $this->console->owe();
        $this->console->control(SessionWire::flush($id));
        $frames = $this->console->frames();
        try {
            do {
                $frame = $frames->receive();
            } while ($frame->seq !== $id);
        } catch (ChannelClosed) {
            $this->console->guard();

            throw ConsoleFault::closed();
        }

        return $frame->text;
    }

    public function close(): void
    {
        $this->console->close();
    }
}
