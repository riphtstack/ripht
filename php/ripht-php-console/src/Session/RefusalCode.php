<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

/**
 * Why the handler ended a session other than by PHP closing it. Mirrors the Rust handler's
 * `session::RefusalCode`; `->value` is its `token()`, the string a refusal frame carries as `refused`.
 */
enum RefusalCode: string
{
    /** The config frame was missing, malformed, or not understood. */
    case ConfigInvalid = 'config_invalid';

    /** The terminal could not be taken: no terminal attached, or it is owned elsewhere. */
    case TerminalUnavailable = 'terminal_unavailable';

    /** Drawing or reading input failed mid-session. */
    case TerminalFailed = 'terminal_failed';

    /** A length prefix past the frame cap, or the stream ended inside a frame. */
    case StreamCorrupt = 'stream_corrupt';

    /** PHP stopped reading event frames. */
    case PeerStalled = 'peer_stalled';

    /** A press, resize or flush outside a capture session, or one that does not decode. */
    case ControlInvalid = 'control_invalid';
}
