<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * CAPABILITIES — hierarchical DI by context, non-Consumer. A composition root
 * provides capabilities on the root context; a child subtree overrides one for
 * itself only (the root is untouched); `bindVerb` hands back a verb with its
 * capabilities pre-resolved, so the call site passes only real arguments — no
 * service locator, no `get()` in userland. Straight-line, no async/await.
 *
 * Run (from the ripht-php crate root):
 *   ./target/debug/run_php php/examples/capabilities.php
 *   composer -d php run example:capabilities
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

interface Greeter
{
    public function greet(string $name): string;
}

final class FormalGreeter implements Greeter
{
    public function greet(string $name): string
    {
        return "Good day, {$name}.";
    }
}

final class CasualGreeter implements Greeter
{
    public function greet(string $name): string
    {
        return "hey {$name}";
    }
}

/**
 * @return array{root: string, child: string, root_after: string, verb: string, inherited: string}
 */
function capabilities_demo(): array
{
    $out = ['root' => '', 'child' => '', 'root_after' => '', 'verb' => '', 'inherited' => ''];

    new Runtime()->run(static function (Context $root) use (&$out): void {
        /** Composition root: provide the process-lived capability once. */
        $root->provide(new FormalGreeter());

        /** A helper resolves the capability from whatever context it is handed. */
        $greetFrom = static fn (Context $c, string $name): string => $c->need(Greeter::class)->greet($name);

        $child = $root->child();
        /** Resolves the root's FormalGreeter. */
        $out['root'] = $greetFrom($root, 'Ada');
        /** The child inherits the root's FormalGreeter. */
        $out['inherited'] = $greetFrom($child, 'Ada');

        /** The child overrides the capability for its subtree only. */
        $child->provide(new CasualGreeter());
        /** The child's own CasualGreeter override. */
        $out['child'] = $greetFrom($child, 'Ada');
        /** The root is unaffected — still FormalGreeter. */
        $out['root_after'] = $greetFrom($root, 'Ada');

        /** bindVerb: the verb arrives pre-wired with Greeter; the caller passes only $name. */
        $verb = $root->bindVerb(
            static fn (Greeter $greeter, string $name): string => $greeter->greet($name),
            [Greeter::class],
        );
        $out['verb'] = is_string($v = $verb('Grace')) ? $v : '';
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(capabilities_demo(), JSON_PRETTY_PRINT), "\n";
}
