<?php

declare(strict_types=1);

namespace Ripht\Console\Native;

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\Wire;

/**
 * Draws a frame by handing the encoded render-intent to the compiled Rust engine.
 *
 * This is the render path for PHP running outside the Ripht runtime (a plain `php` process): it encodes
 * the {@see Element} tree to the versioned wire and pipes it to the package's `bin/ripht-console-render`,
 * which decodes it and draws to the terminal. The binary inherits this process's stdout/stderr, so it
 * sees the real tty and renders with color and the measured width. Under `ripht run` the same wire is
 * drawn in-process instead, by {@see \Ripht\Console\Session\DuplexConsole}.
 *
 * `cargo xtask php-runtime`, run from the Ripht repository root, builds the binary into `bin/`. PHP builds
 * no byte, glyph, or color; it emits reified state and the engine draws it.
 */
final class Renderer
{
    /**
     * Encode and draw one frame. `$ascii` forces the engine's no-color / ASCII fallback.
     *
     * @param list<Element> $elements
     */
    public static function draw(array $elements, bool $ascii = false): void
    {
        $wire = json_encode(Wire::encode($elements), JSON_THROW_ON_ERROR);

        // The engine inherits our stdout/stderr (the real tty) so it renders with color + measured width.
        $descriptors = [0 => ['pipe', 'r'], 1 => STDOUT, 2 => STDERR];
        $process = proc_open(self::command($ascii), $descriptors, $pipes, self::root());

        if (!is_resource($process)) {
            throw ConsoleFault::rendererUnavailable();
        }

        fwrite($pipes[0], $wire);
        fclose($pipes[0]);

        $status = proc_close($process);
        if ($status !== 0) {
            throw ConsoleFault::rendererFailed($status);
        }
    }

    /**
     * The engine invocation: the package's prebuilt binary.
     *
     * @return list<string>
     */
    private static function command(bool $ascii): array
    {
        $binary = self::root() . '/bin/ripht-console-render';
        if (!is_executable($binary)) {
            throw ConsoleFault::rendererUnavailable();
        }

        return $ascii ? [$binary, 'ascii'] : [$binary];
    }

    /** The package root: Native -> src -> the package. */
    private static function root(): string
    {
        return dirname(__DIR__, 2);
    }
}
