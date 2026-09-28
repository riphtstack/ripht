<?php

declare(strict_types=1);

namespace Ripht\Console\Native;

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\Wire;

/**
 * Draws a frame by handing the encoded render-intent to the compiled Rust engine.
 *
 * This is the render half of the terminal capability, reachable without the in-process
 * `ripht_console_render` native: it encodes the {@see Element} tree to the versioned wire and pipes it
 * to the `ripht-console-render` binary, which decodes it and draws to the terminal. The binary inherits
 * this process's stdout/stderr, so it sees the real tty and renders with color and the measured width.
 *
 * The transport is the only thing that changes at Phase 3 — {@see \Ripht\Console\Contract\Console}'s
 * native-backed `render()` will hand the same wire this encodes to the in-process native. PHP still
 * builds no byte, glyph, or color; it emits reified state and the engine draws it. Resolving the binary
 * relative to the workspace root makes this the in-workspace dev/example transport, not a shipped path.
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
     * The engine invocation: a prebuilt binary when one exists (fast), else `cargo run` (compiles once).
     *
     * @return list<string>
     */
    private static function command(bool $ascii): array
    {
        $root = self::root();

        foreach (['release', 'debug'] as $profile) {
            $binary = "{$root}/target/{$profile}/ripht-console-render";
            if (is_executable($binary)) {
                return $ascii ? [$binary, 'ascii'] : [$binary];
            }
        }

        $cargo = ['cargo', 'run', '--quiet', '--manifest-path', "{$root}/Cargo.toml", '-p', 'ripht-console', '--bin', 'ripht-console-render'];

        return $ascii ? [...$cargo, '--', 'ascii'] : $cargo;
    }

    /** The workspace root, four levels up: Native -> src -> php -> ripht-php-console -> root. */
    private static function root(): string
    {
        return dirname(__DIR__, 4);
    }
}
