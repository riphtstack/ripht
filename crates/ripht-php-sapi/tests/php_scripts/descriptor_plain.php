<?php

declare(strict_types=1);

/** The negative control: an ordinary request that touches nothing unusual. */
fwrite(STDOUT, '');
echo 'plain';
