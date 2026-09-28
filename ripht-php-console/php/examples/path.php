<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * PATH — a filesystem-path prompt, non-Consumer. An input with completion suggestions beneath it; the
 * completer is injectable (default: a filesystem glob). Runnable at Phase 5.
 *
 * Run: composer -d php run example:path
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Path;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{path: string}
 */
function path_demo(): array
{
    $out = ['path' => ''];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        // A stub completer keeps the example deterministic; omit it for the filesystem default.
        $completer = static fn (string $prefix): array => array_values(array_filter(
            ['src/', 'tests/', 'vendor/'],
            static fn (string $entry): bool => str_starts_with($entry, $prefix),
        ));
        $out['path'] = Path::fromEnv($c->carried(), 'Project directory', $completer)->run($c);
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(path_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
