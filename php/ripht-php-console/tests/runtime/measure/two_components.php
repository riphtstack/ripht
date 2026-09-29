<?php

declare(strict_types=1);

/**
 * A multi-select and a spinner running concurrently in one session, each in its own region: whether
 * the list stays on screen while the spinner animates.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Prompt\Choice;
use Ripht\Console\Prompt\MultiSelect;
use Ripht\Console\Prompt\Spinner;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Time;

new Runtime()->run(static function (Context $c): void {
    DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): void {
        if (!$console instanceof DuplexConsole) {
            return;
        }
        $spinning = $console->region();
        $picking = $console->region();
        $ctx->parallel([
            static fn (Context $x): array => MultiSelect::fromEnv($picking, 'PICK-FEATURES', [
                new Choice('auth', 'auth'),
                new Choice('cache', 'cache'),
            ])->run($x),
            static fn (Context $x): mixed => Spinner::fromEnv($spinning)->run($x, 'LOADING-DEFAULTS', static function (Context $w): void {
                Time::sleep(1.5);
            }),
        ]);
    });
    echo 'RESULT:' . json_encode(['done' => true]) . "\n";
});
