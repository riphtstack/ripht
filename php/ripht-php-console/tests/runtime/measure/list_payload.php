<?php

declare(strict_types=1);

/** The cost of sending a whole list per keystroke: body bytes and encode time at 100, 1k and 10k items. */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Render\ChoiceList;
use Ripht\Console\Session\SessionWire;

$sizes = [];
foreach ([100, 1_000, 10_000] as $count) {
    $items = array_map(static fn (int $i): string => "item-{$i}", range(1, $count));
    $element = new ChoiceList('LIST', $items, intdiv($count, 2));
    $rounds = 200;
    $start = hrtime(true);
    $bytes = 0;
    for ($i = 0; $i < $rounds; $i++) {
        $bytes = strlen(SessionWire::render([$element]));
    }
    $sizes[$count] = ['bytes' => $bytes, 'encode_us' => round((hrtime(true) - $start) / $rounds / 1000, 1)];
}
echo 'RESULT:' . json_encode($sizes) . "\n";
