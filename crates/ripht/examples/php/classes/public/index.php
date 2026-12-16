<?php

declare(strict_types=1);

use Pine\Pumps\Native\Quote;

$cedar = new Quote('Cedar Cable');
$cedar->add('sump-pro', 2);
$cedar->add('deep-well-400', 1);

$maple = new Quote('Maple Metal');
$maple->add('sump-pro', 1);

foreach ([$cedar, $maple] as $quote) {
    echo $quote->total(), ' ', Quote::currency(), "\n";
}
