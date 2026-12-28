<?php

declare(strict_types=1);

/**
 * Hex rather than JSON: an argument may hold bytes that are not valid UTF-8,
 * which is the whole point of the test, and `json_encode` refuses those.
 */

header('Content-Type: text/plain');

foreach ($argv as $index => $value) {
    echo $index, '=', bin2hex($value), "\n";
}
