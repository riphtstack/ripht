<?php

declare(strict_types=1);

namespace Ripht\Console\Terminal;

/**
 * A named, non-printable key. A {@see KeyEvent} carries EITHER a `KeyCode` (a named key
 * like Enter or an arrow) OR a printable character — never both — so navigation and text
 * entry stay distinct without a consumer parsing escape sequences. Printable characters
 * (including space) are not cases here; they arrive as `KeyEvent::$char`.
 */
enum KeyCode
{
    case Enter;
    case Escape;
    case Tab;
    case BackTab;
    case Backspace;
    case Delete;
    case Insert;
    case Up;
    case Down;
    case Left;
    case Right;
    case Home;
    case End;
    case PageUp;
    case PageDown;
    case F1;
    case F2;
    case F3;
    case F4;
    case F5;
    case F6;
    case F7;
    case F8;
    case F9;
    case F10;
    case F11;
    case F12;
}
