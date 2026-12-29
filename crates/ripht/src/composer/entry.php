#!/usr/bin/env php
<?php

declare(strict_types=1);

$commandName = array_find(
    array_slice($argv, 1),
    static fn (string $argument): bool => !str_starts_with($argument, '-'),
);

if (in_array($commandName, ['self-update', 'selfupdate'], strict: true)) {
    fwrite(STDERR, "Composer {version} is part of this program and updates with it.\n");
    exit(1);
}

$phar = __DIR__.'/../{phar}';
// PHP opens the PHAR again for each file it loads, which is slow on a Windows network share unless
// the PHAR is already open.
$openPhar = fopen($phar, 'rb');
Phar::loadPhar($phar, 'composer.phar');

require 'phar://composer.phar/bin/composer';
