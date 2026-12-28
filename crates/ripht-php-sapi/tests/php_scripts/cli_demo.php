<?php

declare(strict_types=1);

/**
 * CLI-style script: reads $argv, an environment variable, and stdin, then
 * exits non-zero when asked — everything a command-line PHP program does.
 */
fwrite(STDOUT, "script: {$argv[0]}\n");
fwrite(STDOUT, "args:   " . implode(', ', array_slice($argv, 1)) . "\n");
fwrite(STDOUT, "greeting env: " . (getenv('GREETING') ?: '(unset)') . "\n");

// input() feeds the request input stream, not the process STDIN.
$input = file_get_contents('php://input');
fwrite(STDOUT, "input:  {$input}");

if (in_array('--fail', $argv, true)) {
    fwrite(STDERR, "failing as requested\n");
    exit(3);
}
