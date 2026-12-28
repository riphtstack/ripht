<?php

declare(strict_types=1);

namespace Traced;

function fail(): never
{
    throw new \RuntimeException('request failed');
}

fail();
