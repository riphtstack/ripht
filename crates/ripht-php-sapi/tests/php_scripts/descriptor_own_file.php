<?php

declare(strict_types=1);

/** A script that opens its own file and never closes it. The stream has to be
 * usable for the whole request and released with the request. */
$path = sys_get_temp_dir() . '/ripht-descriptor-probe-' . getmypid() . '.txt';
$handle = fopen($path, 'w+');
fwrite($handle, "still mine\n");
rewind($handle);
$read = rtrim((string) fgets($handle));
@unlink($path);
echo $read === 'still mine' ? 'own-file-ok' : 'own-file-broken';
