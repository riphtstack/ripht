<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * RENDER MODES — inline vs alt-screen, non-Consumer. §9: render mode is a per-component MECHANISM
 * default — single/multi-line prompts redraw a card inline (with a pipe-safe transcript fallback);
 * full-screen navigable widgets use the alternate screen buffer, RAII-restored on exit. A component
 * that supports both takes an optional consumer override (a v1.1 addition). This example documents the
 * defaults; runnable now (it just reports the mapping).
 *
 * Run: composer -d php run example:render_modes
 */

require __DIR__ . '/../vendor/autoload.php';

/**
 * @return array{inline_redraw: list<string>, alt_screen: list<string>, note: string}
 */
function render_modes_demo(): array
{
    return [
        'inline_redraw' => ['Input', 'Password', 'Confirm', 'Select', 'MultiSelect', 'Number', 'Path', 'Spinner', 'Progress'],
        'alt_screen' => ['Tree'],
        'note' => 'Inline redraws a live card and falls back to a pipe-safe transcript when not a TTY; '
            . 'alt-screen enters the alternate buffer and is restored on every exit. A component '
            . 'supporting both will take an optional mode override (v1.1).',
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(render_modes_demo(), JSON_PRETTY_PRINT), "\n";
}
