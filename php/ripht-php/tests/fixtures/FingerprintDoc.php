<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\IdentityKeyed;
use Ripht\Contract\Projectable;

/**
 * The plain Projectable behind the fingerprint stages: a string arg and an array arg,
 * enough to tamper with. It supplies a fixed identity so its wire body is a literal
 * {@see FingerprintWire::body()} can spell out byte for byte, with no derived hash.
 */
final readonly class FingerprintDoc implements Projectable, IdentityKeyed
{
    /** @param list<string> $tags */
    public function __construct(
        public string $title,
        public array $tags,
    ) {}

    public function identityKey(): string
    {
        return FingerprintWire::IDENTITY;
    }
}
