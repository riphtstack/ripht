<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/**
 * The variant tag for an {@see \Ripht\Console\Contract\Element}, so a consumer or the wire
 * encoder branches with a `match` on `$kind` instead of `instanceof`. Same idiom as
 * {@see \Ripht\Console\Terminal\TerminalEventKind} and ripht-php's `CompletionStatus`.
 *
 * This is the CLOSED render vocabulary: the only element kinds that exist. A consumer
 * never adds one — inventing a render primitive is mechanism, a ratified addition to this
 * enum + the surface, never a consumer subclass.
 */
enum ElementKind
{
    case Heading;
    case Facts;
    case Table;
    case Status;
    case Listing;
    case Child;
    case Rule;
    case Message;
}
