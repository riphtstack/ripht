<?php

declare(strict_types=1);

$manifest = $argv[1] ?? null;
if (!is_string($manifest) || $manifest === '') {
    fwrite(STDERR, "usage: php tools/verify-checksums.php /path/to/SHA256SUMS\n");

    exit(2);
}

$directory = dirname($manifest);
$lines = file($manifest, FILE_IGNORE_NEW_LINES | FILE_SKIP_EMPTY_LINES);
if ($lines === false || $lines === []) {
    fwrite(STDERR, "could not read checksum manifest: {$manifest}\n");

    exit(2);
}

$failed = false;
foreach ($lines as $line) {
    if (preg_match('/\A([a-f0-9]{64}) {2}([A-Za-z0-9][A-Za-z0-9._-]*)\z/D', $line, $matches) !== 1) {
        fwrite(STDERR, "invalid checksum entry: {$line}\n");
        $failed = true;

        continue;
    }

    $name = $matches[2];
    $path = $directory . DIRECTORY_SEPARATOR . $name;
    if (!is_file($path)) {
        fwrite(STDERR, "missing  {$name}\n");
        $failed = true;

        continue;
    }

    $actual = hash_file('sha256', $path);
    if (!is_string($actual) || !hash_equals($matches[1], $actual)) {
        fwrite(STDERR, "FAILED  {$name}\n");
        $failed = true;

        continue;
    }

    fwrite(STDOUT, "OK      {$name}\n");
}

exit($failed ? 1 : 0);
