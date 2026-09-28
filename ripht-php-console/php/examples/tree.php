<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * TREE — a navigable tree selector, non-Consumer. Arrows move; Right/Space expand, Left collapse; Enter
 * returns the chosen node's value. The prompt flattens the visible nodes each frame; the engine draws
 * the indent + expand markers. Runnable at Phase 5.
 *
 * Run: composer -d php run example:tree
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Tree;
use Ripht\Console\Prompt\TreeItem;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{chosen: string}
 */
function tree_demo(): array
{
    $out = ['chosen' => ''];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        $out['chosen'] = Tree::fromEnv($c->carried(), [
            new TreeItem('src', 'src', [
                new TreeItem('Contract', 'src/Contract'),
                new TreeItem('Render', 'src/Render'),
            ]),
            new TreeItem('tests', 'tests'),
        ])->run($c);
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(tree_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
