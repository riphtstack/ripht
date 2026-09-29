<?php

declare(strict_types=1);

/**
 * The scope's carried value belongs to the application. A session opened on a scope that carries
 * `'app-env'` hands `$work` that same scope, so `carried()` inside the work still reads `'app-env'`.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

new Runtime()->run(static function (Context $c): void {
    $app = $c->withCarried('app-env');
    $carried = DuplexConsole::session(
        $app,
        SessionMode::Inline,
        null,
        static fn (Context $ctx, Console $console): mixed => $ctx->carried(),
    );

    echo 'RESULT:' . json_encode(['carried' => $carried]) . "\n";
});
