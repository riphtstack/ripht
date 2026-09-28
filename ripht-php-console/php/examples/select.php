<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * SELECT — a single-choice list with type-to-filter, non-Consumer. Shows labels, returns the chosen
 * value. Typing narrows; arrows move; Enter chooses. Runnable at Phase 5.
 *
 * Run: composer -d php run example:select
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Choice;
use Ripht\Console\Prompt\Select;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{driver: string}
 */
function select_demo(): array
{
    $out = ['driver' => ''];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        $out['driver'] = Select::fromEnv($c->carried(), 'Database driver', [
            new Choice('MySQL', 'mysql'),
            new Choice('PostgreSQL', 'pgsql'),
            new Choice('SQLite', 'sqlite'),
        ])->run($c);
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(select_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
