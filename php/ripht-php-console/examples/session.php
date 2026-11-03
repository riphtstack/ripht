<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\LogicFault;
use Ripht\Console\Session\DuplexConsole;
use Ripht\Console\Session\SessionMode;
use Ripht\Console\Theme\Brand;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/** @param list<Element> $elements */
function example_session(array $elements, ?Brand $brand = null): void
{
    new Runtime()->run(static function (Context $ctx) use ($elements, $brand): void {
        DuplexConsole::session(
            $ctx,
            SessionMode::Inline,
            $brand,
            static function (Context $work, Console $console) use ($elements): void {
                if (!$console instanceof DuplexConsole) {
                    throw LogicFault::consoleImplementation();
                }
                $regions = [];
                $console->batch(static function () use ($console, $elements, &$regions): void {
                    foreach ($elements as $index => $element) {
                        if ($index === 0) {
                            $console->render($element);
                            continue;
                        }
                        $region = $console->region();
                        $regions[] = $region;
                        $region->render($element);
                    }
                });
                $console->flush();
            },
        );
    });
}
