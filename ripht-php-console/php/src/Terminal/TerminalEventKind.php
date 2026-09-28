<?php

declare(strict_types=1);

namespace Ripht\Console\Terminal;

/**
 * The variant tag for a {@see TerminalEvent}, so a consumer can branch with a `match`
 * on `$kind` instead of a chain of `instanceof`. Mirrors ripht-php's `CompletionStatus`
 * idiom (an enum tag alongside the sealed variant classes), so terminal events and
 * completions read with one idiom across both libraries.
 */
enum TerminalEventKind
{
    case Key;
    case Mouse;
    case Resize;
    case Focus;
    case Paste;
    case Interrupt;
}
