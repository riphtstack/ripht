<?php

declare(strict_types=1);

namespace Ripht\Console\Contract;

/**
 * One inbound session frame, classified. The duplex's event handler branches on the variant and never
 * catches: a frame this side cannot read arrives as a value, not an exception, because a throwing
 * handler tears the whole duplex down.
 *
 * Sealed: the only implementations are {@see \Ripht\Console\Session\ReadyFrame},
 * {@see \Ripht\Console\Session\RefusedFrame}, {@see \Ripht\Console\Session\EventFrame}, and
 * {@see \Ripht\Console\Session\BadFrame}.
 */
interface Inbound
{
}
