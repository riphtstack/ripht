<?php

declare(strict_types=1);

/**
 * Seven regions changed inside one batch send one frame; the same changes outside a batch send seven.
 * A nested batch sends once, at its outermost end, and a batch that throws still sends its changes.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Render\Message;
use Ripht\Console\Render\Tone;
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
        $regions = array_map(static fn (int $i): mixed => $console->region(), range(1, 7));
        $paint = static function (string $round) use ($regions): void {
            foreach ($regions as $i => $region) {
                $region->render(new Message(Tone::Info, "{$round}-PANEL-{$i}"));
            }
        };

        $before = $console->emits();
        $console->batch(static fn () => $paint('BATCHED'));
        $batched = $console->emits() - $before;
        // Both ends keep only the newest frame, so the batched one gets a moment on screen.
        Time::sleep(0.2);

        $before = $console->emits();
        $paint('LOOSE');
        $loose = $console->emits() - $before;

        $before = $console->emits();
        $console->batch(static fn () => $console->batch(static fn () => $paint('NESTED')));
        $nested = $console->emits() - $before;

        $before = $console->emits();
        $caught = false;
        try {
            $console->batch(static function () use ($paint): void {
                $paint('THROWN');
                throw new \RuntimeException('inside the batch');
            });
        } catch (\RuntimeException) {
            $caught = true;
        }
        $thrown = $console->emits() - $before;

        return ['batched' => $batched, 'loose' => $loose, 'nested' => $nested, 'thrown' => $thrown, 'caught' => $caught];
    });
    echo 'RESULT:' . json_encode($result) . "\n";
});
