<?php

require __DIR__ . '/../vendor/fir/money/dollars.php';

function plank_weight(int $count): string
{
    return $count * 4 . ' kg';
}

echo dollars('1250.5'), "\n";

try {
    echo plank_weight('12'), "\n";
} catch (TypeError $error) {
    echo 'TypeError on line ', $error->getTrace()[0]['line'], "\n";
}

try {
    require __DIR__ . '/../plugins/discount.php';
} catch (CompileError $error) {
    echo basename($error->getFile()), ':', $error->getLine(), ' ', $error->getMessage(), "\n";
}
