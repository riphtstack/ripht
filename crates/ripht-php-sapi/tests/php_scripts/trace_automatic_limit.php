<?php

declare(strict_types=1);

namespace AutomaticLimit;

function leaf(int $value): int
{
    return $value + 1;
}

for ($value = 0; $value < 4_100; $value++) {
    leaf($value);
}
