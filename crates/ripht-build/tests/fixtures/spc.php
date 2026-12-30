<?php

declare(strict_types=1);

if ($argv[1] === '--version') {
    echo 'StaticPHP 3.0.0';
    exit;
}

$directories = match ($argv[1]) {
    'craft' => ['buildroot', 'source', 'downloads'],
    'dump-license' => ['provider-licenses'],
};

foreach ($directories as $directory) {
    if (!rename(getenv('RIPHT_TEST_SPC').'/'.$directory, $directory)) {
        exit(1);
    }
}

if ($argv[1] === 'craft') {
    $config = 'buildroot/bin/php-config';
    file_put_contents($config, str_replace('@prefix@', realpath('buildroot'), file_get_contents($config)));
}
