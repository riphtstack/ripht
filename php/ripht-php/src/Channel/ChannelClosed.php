<?php

declare(strict_types=1);

namespace Ripht\Channel;

/** Thrown by `Channel::receive()` when the channel is closed AND drained. */
class ChannelClosed extends \RuntimeException {}
