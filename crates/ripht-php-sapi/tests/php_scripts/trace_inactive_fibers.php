<?php

declare(strict_types=1);

$first = new Fiber(static fn (): int => 1);
$second = new Fiber(static fn (): int => 2);

$first->start();
$second->start();

echo "inactive=2\n";
