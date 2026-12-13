<?php

namespace Traced;

function fail(): never
{
    throw new \RuntimeException('request failed');
}

fail();
