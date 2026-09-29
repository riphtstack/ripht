<?php

declare(strict_types=1);

/**
 * A spinner and a multi-select in two regions of one session. The spinner's region is created first,
 * so each engine tick repaints from the spinner down through the list; its region closes after one
 * second while the list keeps focus, and the keys typed after that reach the list.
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
    $result = DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): array {
        if (!$console instanceof DuplexConsole) {
            return [];
        }
        $spinning = $console->region();
        $picking = $console->region();
        $spinnerClosedAt = 0;
        $answeredAt = 0;

        $outcomes = $ctx->parallel([
            static function (Context $x) use ($picking, &$answeredAt): mixed {
                try {
                    $answer = MultiSelect::fromEnv($picking, 'PICK-FEATURES', [
                        new Choice('auth', 'auth'),
                        new Choice('cache', 'cache'),
                    ])->run($x);
                    $answeredAt = hrtime(true);

                    return $answer;
                } finally {
                    $picking->close();
                }
            },
            static function (Context $x) use ($spinning, &$spinnerClosedAt): null {
                try {
                    Spinner::fromEnv($spinning)->run($x, 'LOADING-DEFAULTS', static function (Context $w): void {
                        Time::sleep(1.0);
                    });
                } finally {
                    $spinning->close();
                    $spinnerClosedAt = hrtime(true);
                }

                return null;
            },
        ]);

        return ['answer' => $outcomes[0]->value(), 'spinner_closed_first' => $spinnerClosedAt > 0 && $spinnerClosedAt < $answeredAt];
    });
    echo 'RESULT:' . json_encode($result) . "\n";
});
