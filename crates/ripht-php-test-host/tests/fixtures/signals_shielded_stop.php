<?php

declare(strict_types=1);

/**
 * A Runtime whose `$main` parks in a shield with a 10 s grace for `SHIELD_MS` milliseconds. It
 * prints `PARKED` on stderr once the shield runs and `UNIT_DONE` when the shield's work ends, so
 * a signal sent after `PARKED` measures how long the host lets the run go on before it forces
 * the exit.
 *
 * The `Ripht\` sources come from `RIPHT_PHP_SOURCES`, so no Composer install is needed.
 */

spl_autoload_register(static function (string $class): void {
    if (str_starts_with($class, 'Ripht\\')) {
        require getenv('RIPHT_PHP_SOURCES') . '/' . str_replace('\\', '/', substr($class, 6)) . '.php';
    }
});

use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$seconds = (int) getenv('SHIELD_MS') / 1000;

new Runtime()->run(static function (Context $c) use ($seconds): void {
    $c->shielded(static function () use ($seconds): void {
        fwrite(STDERR, "PARKED\n");
        Time::sleep($seconds);
        fwrite(STDERR, "UNIT_DONE\n");
    }, 10.0);
    Time::sleep(30.0);
});
