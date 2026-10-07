<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * TREE — a navigable tree selector. Under `ripht run`:
 *
 *   $picked = new Tree($console, $items)->run($ctx);
 *
 * The reducer flattens the tree honoring the expanded set and tracks the cursor; the engine owns the
 * indent, the expand/collapse and leaf markers, and the highlight. Here we draw one representative frame
 * of the visible nodes. Live navigation (a full-screen, alt-screen widget) needs the Ripht runtime.
 *
 * Run (from the package root):
 *   ripht run examples/tree.php
 *   bin/ripht run examples/tree.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\Tree;
use Ripht\Console\Render\TreeNode;

/**
 * @return list<Element>
 */
function tree_demo(): array
{
    return [
        new Tree(
            [
                new TreeNode('src', 0, true, true),
                new TreeNode('Contract', 1, true, false),
                new TreeNode('Render', 1, false, false),
                new TreeNode('tests', 0, true, false),
            ],
            1,
        ),
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(tree_demo());
}
