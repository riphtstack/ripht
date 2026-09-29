<?php
/* A child spawned by the request reports the descriptors it inherited.
 *
 * `$argv[1]` is a shell census that prints one `fd inode` line per open
 * descriptor. Descriptors 0 and 2 pass through; descriptor 1 is a pipe back to
 * this script. */
$process = proc_open(['sh', '-c', $argv[1]], [1 => ['pipe', 'w']], $pipes);
if ($process === false) {
    exit(91);
}

echo stream_get_contents($pipes[1]);
fclose($pipes[1]);
exit(proc_close($process));
