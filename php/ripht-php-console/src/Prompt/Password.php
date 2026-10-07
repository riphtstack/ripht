<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Contract\Console;
use Ripht\Console\Contract\Prompt;
use Ripht\Contract\Context;

/**
 * A password prompt that composes an {@see Input} with masking on. The behavior (the reducer and run
 * loop) is `Input`'s; only the rendered value is replaced with placeholders. Returns the entered string.
 *
 * @implements Prompt<string>
 */
final class Password implements Prompt
{
    private readonly Input $input;

    public function __construct(
        Console $console,
        string $label,
    ) {
        $this->input = new Input($console, $label, mask: true);
    }

    public function run(Context $ctx): string
    {
        return $this->input->run($ctx);
    }
}
