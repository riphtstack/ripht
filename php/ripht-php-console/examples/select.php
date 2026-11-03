<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * SELECT — a single-choice list with type-to-filter. Under `ripht run`:
 *
 *   $driver = new Select($console, 'database driver', [
 *       new Choice('MySQL', 'mysql'), new Choice('PostgreSQL', 'pgsql'), new Choice('SQLite', 'sqlite'),
 *   ])->run($ctx);
 *
 * The reducer owns which items match the typed filter and the active index; the engine owns the marker
 * and the highlight. Here we draw one representative frame with the second item active. Live navigation
 * needs the Ripht runtime.
 *
 * Run (from the package root):
 *   ripht run examples/select.php
 *   bin/ripht run examples/select.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\ChoiceList;

/**
 * @return list<Element>
 */
function select_demo(): array
{
    return [new ChoiceList('database driver', ['mysql', 'pgsql', 'sqlite'], 1, null)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(select_demo());
}
