<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * CANCELLATION — one model, non-Consumer. A deadline and a Ctrl-C both surface as the SAME `Cancelled`
 * outcome, and the terminal is restored either way (the console session's handler restores it). In a real app
 * (Phase 5):
 *
 *   new Runtime()->run(static function (Context $c): void {
 *       [$name] = $c->withDeadline(5.0)->parallel([
 *           static fn (Context $x): string => Input::fromEnv($x->carried(), 'Name (5s)')->run($x),
 *       ]);
 *       // whether the 5s elapsed or the user hit Ctrl-C, the outcome is Cancelled — and the terminal is restored.
 *   });
 *
 * Here we draw one representative frame of that bounded prompt with a note on the single cancellation
 * model. The live deadline/Ctrl-C behavior arrives at Phase 5.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/cancellation.php
 *   composer -d php run example:cancellation
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\InputField;
use Ripht\Console\Render\Message;
use Ripht\Console\Render\Tone;

/**
 * @return list<Element>
 */
function cancellation_demo(): array
{
    return [
        new InputField('Name (5s)', 'gr', 2, false),
        new Message(Tone::Info, 'a deadline and Ctrl-C both settle as one Cancelled; the terminal restores either way'),
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(cancellation_demo());
}
