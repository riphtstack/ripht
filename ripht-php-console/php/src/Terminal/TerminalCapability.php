<?php

declare(strict_types=1);

namespace Ripht\Console\Terminal;

use Ripht\Contract\Capability;

/**
 * The one enum-backed capability this lib needs (§6): terminal access. A consumer's `Env` binds a
 * {@see \Ripht\Console\Contract\Console} to this token, and a prompt resolves it at dispatch from the
 * scope's carried value. Backed string so it keys a capability map; implements ripht-php's
 * `Capability` (a `\UnitEnum`), the core's typed capability marker.
 */
enum TerminalCapability: string implements Capability
{
    case Terminal = 'terminal';
}
