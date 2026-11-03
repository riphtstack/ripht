<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * PASSWORD — a masked input. Under `ripht run`:
 *
 *   $secret = new Password($console, 'passphrase')->run($ctx);
 *
 * Password is Input with `mask` set: the reducer keeps the real value, and PHP's render-wire encoder
 * replaces it with one mask glyph per character before transport. Here we draw one representative
 * frame; live keystrokes need the Ripht runtime.
 *
 * Run (from the package root):
 *   ripht run examples/password.php
 *   bin/ripht run examples/password.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\InputField;

/**
 * @return list<Element>
 */
function password_demo(): array
{
    return [new InputField('passphrase', 'hunter2', 7, true)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(password_demo());
}
