<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * TREE — a navigable tree selector, non-Consumer. In a real app (Phase 5):
 *
 *   $picked = Tree::fromEnv($ctx->carried(), $items)->run($ctx);
 *
 * The reducer flattens the tree honoring the expanded set and tracks the cursor; the engine owns the
 * indent, the expand/collapse and leaf markers, and the highlight. Here we draw one representative frame
 * of the visible nodes. Live navigation (a full-screen, alt-screen widget) arrives at Phase 5.
 *
 * Run:
 *   ~/.ripht/php/bin/php php/examples/tree.php
 *   composer -d php run example:tree
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Native\Renderer;
use Ripht\Console\Render\Tree;
use Ripht\Console\Render\TreeNode;

/**
 * @return list<Element>
 */
function tree_demo(): array
{
    // The visible rows after expanding `src` — the cursor rests on `Contract`.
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
    Renderer::draw(tree_demo());
}
