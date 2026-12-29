<?php

declare(strict_types=1);

/**
 * Preloaded by tests/native_owned_preload.rs. Records what an owned native and
 * a classic native answer while opcache preloads, inside engine startup.
 */
$callable = owned_preload(...);

file_put_contents(getenv('RIPHT_TEST_PRELOAD_OUT'), json_encode([
    'direct' => owned_preload(),
    'first_class' => $callable(),
    'classic' => owned_preload_classic(),
], JSON_THROW_ON_ERROR));
