<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * PASSWORD — a masked input, non-Consumer. Same as Input with masking; the engine substitutes a mask
 * glyph per character. This demo returns only the length (never echo a secret). Runnable at Phase 5.
 *
 * Run: composer -d php run example:password
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Prompt\Password;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{length: int}
 */
function password_demo(): array
{
    $out = ['length' => 0];

    new Runtime()->run(static function (Context $c) use (&$out): void {
        $secret = Password::fromEnv($c->carried(), 'Passphrase')->run($c);
        $out['length'] = mb_strlen($secret);
    });

    return $out;
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    try {
        echo json_encode(password_demo(), JSON_PRETTY_PRINT), "\n";
    } catch (ConsoleFault $fault) {
        echo json_encode(['runnable_at' => 'phase 5', 'reason' => $fault->getMessage()], JSON_PRETTY_PRINT), "\n";
    }
}
