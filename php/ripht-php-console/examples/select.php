<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * SELECT — a single-choice list with type-to-filter, non-Consumer. In a real app (Phase 5):
 *
 *   $driver = Select::fromEnv($ctx->carried(), 'database driver', [
 *       new Choice('MySQL', 'mysql'), new Choice('PostgreSQL', 'pgsql'), new Choice('SQLite', 'sqlite'),
 *   ])->run($ctx); // 'mysql' | 'pgsql' | 'sqlite'
 *
 * The reducer owns which items match the typed filter and the active index; the engine owns the marker
 * and the highlight. Here we draw one representative frame with the second item active. Live navigation
 * arrives at Phase 5.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/select.php
 *   composer -d php run example:select
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\ChoiceList;

/**
 * @return list<Element>
 */
function select_demo(): array
{
    // Item labels are what the engine draws; the reducer maps the active label back to its Choice value.
    return [new ChoiceList('database driver', ['mysql', 'pgsql', 'sqlite'], 1, null)];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    Renderer::draw(select_demo());
}
