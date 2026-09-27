<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * Thrown by `Channel::send()` when the channel is already closed — or when a
 * parked sender is woken by a `close()`, its un-sent value dropped. It extends
 * `ChannelClosed`, so `catch (ChannelClosed)` covers both the send and receive
 * sides of a closed channel.
 */
final class SendOnClosed extends ChannelClosed {}
