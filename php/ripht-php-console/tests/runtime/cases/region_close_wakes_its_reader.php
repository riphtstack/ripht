<?php

declare(strict_types=1);

/* A fiber parked on a region's events wakes with ChannelClosed when another fiber closes the region. */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Channel\ChannelClosed;
use Ripht\Console\Contract\Console;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Time;

new Runtime()->run(static function (Context $c): void {
    $result = DuplexConsole::session($c, SessionMode::Inline, null, static function (Context $ctx, Console $console): array {
        if (!$console instanceof DuplexConsole) {
            return ['woke' => 'no-session', 'brand_closed' => false];
        }
        $region = $console->region();

        $outcomes = $ctx->parallel([
            static function (Context $x) use ($region): string {
                $events = $region->events($x);
                try {
                    $events->receive();

                    return 'event';
                } catch (ChannelClosed) {
                    return 'closed';
                }
            },
            static function (Context $x) use ($region): null {
                Time::sleep(0.3);
                $region->close();

                return null;
            },
        ]);

        $outcome = $outcomes[0]->value();
        $brandClosed = false;
        try {
            $region->brand();
        } catch (ConsoleFault) {
            $brandClosed = true;
        }

        return [
            'woke' => is_string($outcome) ? $outcome : 'invalid-outcome',
            'brand_closed' => $brandClosed,
        ];
    });
    echo 'RESULT:' . json_encode($result) . "\n";
});
