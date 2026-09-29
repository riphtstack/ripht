<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Local\Inheritance;
use Ripht\Local\Key;

/** The fiber-local key a caller binds before crossing a process with `runProcess`. */
const PROBE = new Key(Inheritance::Inherit);
