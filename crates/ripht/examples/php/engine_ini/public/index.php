<?php

declare(strict_types=1);

foreach (['memory_limit', 'opcache.memory_consumption', 'opcache.revalidate_freq'] as $directive) {
    echo $directive, '=', ini_get($directive), "\n";
}
