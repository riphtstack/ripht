<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/** The consumer's own fault when a scope carries no far Env — never an engine fault. */
final class MissingEnv extends \RuntimeException
{
    public static function notEstablished(): self
    {
        return new self('the far scope carried no Env');
    }
}
