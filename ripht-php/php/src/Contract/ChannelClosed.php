<?php

declare(strict_types=1);

namespace Ripht\Contract;

/** Thrown by `Channel::receive()` when the channel is closed AND drained. */
final class ChannelClosed extends \RuntimeException {}
