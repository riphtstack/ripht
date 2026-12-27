<?php

// Spends processor time too, which PHP's timer counts on Linux.
$until = microtime(true) + 0.8;
while (microtime(true) < $until);

return false;
