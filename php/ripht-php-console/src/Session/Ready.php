<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

/**
 * The handler's `{"v":3,"ready":true}` frame: the terminal is set up and the session config is
 * applied. PHP sends nothing after the config until it reads this, so a render can never overtake the
 * config on the duplex's coalescing lane.
 */
final readonly class Ready
{
}
