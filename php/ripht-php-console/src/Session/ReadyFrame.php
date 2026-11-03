<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Console\Contract\Inbound;

/** The handler's ready frame arrived: the terminal is set up and renders may follow. */
final readonly class ReadyFrame implements Inbound
{
}
