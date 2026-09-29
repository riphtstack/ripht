<?php

declare(strict_types=1);

/**
 * A Runtime parked in `Duplex::finish` on an `echo` channel whose endpoint holds its
 * end open after EOF, so a cancel leaves the channel draining for the whole drain
 * bound. Prints `READY` on stderr once the endpoint answered `RDY`.
 *
 * The `Ripht\` sources come from `RIPHT_PHP_SOURCES`, so no Composer install is needed.
 */

spl_autoload_register(static function (string $class): void {
    if (str_starts_with($class, 'Ripht\\')) {
        require getenv('RIPHT_PHP_SOURCES') . '/' . str_replace('\\', '/', substr($class, 6)) . '.php';
    }
});

use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Runtime\Runtime;
use Ripht\Time;

new Runtime()->run(static function (Context $c): void {
    $ready = false;
    $duplex = Duplex::open($c, 'echo', Policy::lossless());
    $duplex->onEvent(static function (string $frame) use (&$ready): void {
        $ready = $ready || $frame === 'RDY';
    });
    $duplex->emit('events=0 drain_us=0 hold_on_eof=1');
    while (!$ready) {
        Time::sleep(0.002);
    }
    fwrite(STDERR, "READY\n");
    $duplex->finish(30.0);
});
