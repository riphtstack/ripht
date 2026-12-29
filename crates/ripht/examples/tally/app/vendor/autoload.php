<?php

declare(strict_types=1);

/**
 * Stands in for the autoloader that `composer install --no-dev` writes.
 */
spl_autoload_register(static function (string $class): void {
    if (str_starts_with($class, 'Tally\\')) {
        $name = substr($class, strlen('Tally\\'));
        require dirname(__DIR__) . "/src/{$name}.php";
    }
});
