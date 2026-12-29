<?php

declare(strict_types=1);

namespace TestChild;

require __DIR__ . '/../frames.php';

/**
 * A stand-in for the runtime library's fork-child entry, installed as a test
 * application's `vendor/autoload.php`, so `ripht run`'s fork is tested without
 * Composer or that library. It reads one length-prefixed init frame from the
 * inherited handle and replies with one JSON frame describing what the child saw.
 */
final class Entry
{
    public static function main(): int
    {
        $handle = getenv('RIPHT_CHILD_HANDLE');

        if ($handle === false) {
            return 96;
        }

        $handle = (int) $handle;
        $init = readFrame($handle);

        if ($init === null) {
            return 95;
        }

        /** @var array{body: string, fp: string} $wire */
        $wire = json_decode($init, true, 8, JSON_THROW_ON_ERROR);
        $reply = json_encode([
            'variables' => array_keys(getenv()),
            'verify' => ripht_fingerprint_verify($wire['body'], $wire['fp']),
        ], JSON_THROW_ON_ERROR);

        return writeFrame($handle, $reply) ? 0 : 94;
    }
}
