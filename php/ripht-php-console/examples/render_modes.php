<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * RENDER MODES — inline vs alt-screen. The session owner chooses the mode: prompts may redraw inline,
 * while full-screen navigable widgets may use the alternate screen buffer, restored on every exit.
 * This example draws the mapping and a representative inline card through the engine.
 *
 * Run (from the package root):
 *   ripht run examples/render_modes.php
 *   bin/ripht run examples/render_modes.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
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
        new InputField('project name', 'grace', 5, false),
        new Message(
            Tone::Info,
            'inline redraws a live card on the current screen; alt-screen enters the alternate buffer '
            . 'and is restored on every exit',
            'a component supporting both takes an optional mode override (§9)',
        ),
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(render_modes_demo());
}
