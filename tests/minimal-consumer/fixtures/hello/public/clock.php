<?php

declare(strict_types=1);

header('Content-Type: text/event-stream');

for ($tick = 1; $tick <= 3; $tick++) {
    echo 'data: ', date('H:i:s'), "\n\n";
    flush();
    sleep(1);
}
