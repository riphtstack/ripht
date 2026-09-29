<?php

declare(strict_types=1);

/**
 * A Runtime whose `$main` sends itself SIGTERM as its first statement, then parks on a
 * 30 s timer under an `onReap` that prints `REAPED` on stderr. The signal lands as `$main`
 * starts, so a cooperative exit proves the `signals` subscription was live by then.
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

new Runtime()->run(static function (Context $c): void {
    posix_kill(posix_getpid(), SIGTERM);
    $c->onReap(static function (): void {
        fwrite(STDERR, "REAPED\n");
    });
    Time::sleep(30.0);
});
