<?php

declare(strict_types=1);

/**
 * Raises a warning and then a compile fatal inside a fiber.
 *
 * A fiber takes its error_reporting from the INI entry when it starts, so an
 * engine whose entry reads as 0 inside the fiber prints neither message.
 */

$outside = error_reporting();

(new Fiber(function () use ($outside): void {
    echo 'outside=', $outside, "\n";
    echo 'inside=', error_reporting(), "\n";
    trigger_error('fiber warning', E_USER_WARNING);
    eval('final class RiphtFiberFinal {} class RiphtFiberChild extends RiphtFiberFinal {}');
}))->start();
