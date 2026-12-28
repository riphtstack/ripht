<?php

declare(strict_types=1);

/** A script that closes the standard streams it was given.
 *
 * Under php-cli this would take the process's own stdout with it, which is why
 * php-cli marks the streams no-close. Here each one wraps a `dup`, so this
 * closes only the copies handed to this request. */
fclose(STDIN);
fclose(STDOUT);
fclose(STDERR);
echo 'closed';
