<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * PASSWORD — a masked input. Under `ripht run`:
 *
 *   $secret = Password::fromEnv($ctx->carried(), 'passphrase')->run($ctx); // string
 *
 * Password is Input with `mask` set: the reducer keeps the real value, and the engine substitutes the
 * mask glyph for each character when drawing. Here we draw one representative frame; live keystrokes
 * need the Ripht runtime.
 *
 * Run (from the package root):
 *   ~/.ripht/php/bin/php examples/password.php
 *   composer run example:password
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\InputField;

/**
 * @return list<Element>
 */
function password_demo(): array
{
    // The value is real state; `mask: true` tells the engine to draw the mask glyph, never the value.
    return [new InputField('passphrase', 'hunter2', 7, true)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(password_demo());
}
