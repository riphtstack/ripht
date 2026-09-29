<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * The resume payload the scheduler hands a channel-parked fiber when the channel
 * is closed while it waits: a parked `receive` turns it into `ChannelClosed`, a
 * parked `send` into `SendOnClosed`.
 */
final readonly class Closed {}
