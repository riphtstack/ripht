<?php

declare(strict_types=1);

namespace Ripht\Duplex;

/** An outbound frame was offered after the duplex stopped accepting frames. */
final class EmitOnClosed extends \LogicException
{
    private function __construct(
        string $message,
    ) {
        parent::__construct($message);
    }

    public static function closed(): self
    {
        return new self('Duplex::emit on a closed channel');
    }

    public static function finished(): self
    {
        return new self('Duplex::emit after finish');
    }
}
