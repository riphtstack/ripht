<?php

declare(strict_types=1);

header('Content-Type: text/plain');
header('X-Ripht-Example: response-sink');

echo "first chunk\n";
flush();
echo "second chunk\n";
