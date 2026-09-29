<?php

declare(strict_types=1);

/**
 * A three-item select given five Downs, a resize and Enter: only the frames that change the view are
 * sent, so the Downs past the last item and the resize send nothing.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Prompt\Choice;
use Ripht\Console\Prompt\Select;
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
        $outcomes = $ctx->parallel([
            static fn (Context $x): mixed => Select::fromEnv($console, 'IGNORE-LIST', [
                new Choice('one', 'one'),
                new Choice('two', 'two'),
                new Choice('three', 'three'),
            ])->run($x),
            static function (Context $x): null {
                Time::sleep(0.2);
                shell_exec('stty cols 100 rows 30');

                return null;
            },
        ]);

        return ['answer' => $outcomes[0]->value(), 'emits' => $console->emits()];
    });
    echo 'RESULT:' . json_encode($result) . "\n";
});
