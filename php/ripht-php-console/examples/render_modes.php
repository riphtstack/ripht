<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * RENDER MODES — inline vs alt-screen, non-Consumer. Render mode is a per-component MECHANISM default:
 * single/multi-line prompts redraw a card inline (with a pipe-safe transcript fallback); full-screen
 * navigable widgets use the alternate screen buffer, RAII-restored on exit. A component that supports
 * both takes an optional consumer override (v1.1). This example draws the mapping and a representative
 * inline card through the engine.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/render_modes.php
 *   composer -d php run example:render_modes
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\Facts;
use Ripht\Console\Render\Heading;
use Ripht\Console\Render\InputField;
use Ripht\Console\Render\Level;
use Ripht\Console\Render\Message;
use Ripht\Console\Render\Text;
use Ripht\Console\Render\Tone;

/**
 * @return list<Element>
 */
function render_modes_demo(): array
{
    return [
        new Heading('Render modes', Level::Section),
        new Facts([
            ['inline redraw', new Text('Input, Password, Confirm, Select, MultiSelect, Number, Path, Spinner, Progress')],
            ['alt-screen', new Text('Tree')],
        ]),
        // A representative inline card — the shape a single-line prompt redraws in place.
        new InputField('project name', 'grace', 5, false),
        new Message(
            Tone::Info,
            'inline redraws a live card and falls back to a pipe-safe transcript off a TTY; alt-screen '
            . 'enters the alternate buffer and is restored on every exit',
            'a component supporting both takes an optional mode override (v1.1)',
        ),
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(render_modes_demo());
}
