<?php

declare(strict_types=1);

namespace Greeter;

final class Greeting
{
    public function __construct(private string $name)
    {
    }

    public function line(): string
    {
        return "Hello, {$this->name}";
    }
}
