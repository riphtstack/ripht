<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * CANCELLATION — one model. A deadline and a Ctrl-C both surface as the SAME `Cancelled`
 * outcome, and the terminal is restored either way (the console session's handler restores it). Under `ripht run`:
 *
 *   new Runtime()->run(static function (Context $c): void {
 *       DuplexConsole::session($c, SessionMode::Inline, null, static fn (Context $ctx, Console $console): array
 *           => $ctx->withDeadline(5.0)->parallel([
 *               static fn (Context $x): string => new Input($console, 'Name (5s)')->run($x),
 *           ]));
 *   });
 *
 * Here we draw one representative frame of that bounded prompt with a note on the single cancellation
 * model; the live deadline/Ctrl-C behavior needs the Ripht runtime's console session.
 *
 * Run (from the package root):
 *   ripht run examples/cancellation.php
 *   bin/ripht run examples/cancellation.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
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
    example_session(cancellation_demo());
}
