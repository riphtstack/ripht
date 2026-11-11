<?php

declare(strict_types=1);

$koi8Greeting = "\xf0\xd2\xc9\xd7\xc5\xd4";
$koi8Document = simplexml_load_string(
    "<?xml version=\"1.0\" encoding=\"KOI8-R\"?>\n<greeting>{$koi8Greeting}</greeting>",
);

$checks = [
    'UTF-8 to ISO-8859-1' => iconv('UTF-8', 'ISO-8859-1', 'Grüße') === "Gr\xfc\xdfe",
    'ISO-8859-1 to UTF-8' => iconv('ISO-8859-1', 'UTF-8', "Gr\xfc\xdfe") === 'Grüße',
    'UTF-8 to CP437' => iconv('UTF-8', 'CP437', 'Grüße') === "Gr\x81\xe1e",
    'CP437 to UTF-8' => iconv('CP437', 'UTF-8', "Gr\x81\xe1e") === 'Grüße',
    'iconv_strlen in UTF-8' => iconv_strlen('Grüße €', 'UTF-8') === 7,
    'UTF-8 to KOI8-R' => iconv('UTF-8', 'KOI8-R', 'Привет') === $koi8Greeting,
    'a KOI8-R document in SimpleXML' => $koi8Document !== false && (string) $koi8Document === 'Привет',
];

foreach ($checks as $name => $passed) {
    echo $passed ? 'PASS' : 'FAIL', " {$name}", PHP_EOL;
}

exit(in_array(false, $checks, true) ? 1 : 0);
