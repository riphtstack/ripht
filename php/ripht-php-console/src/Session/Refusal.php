<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

/**
 * The handler's `{"v":3,"refused":<code>,"detail":<text>}` frame: the session ended for a reason other
 * than PHP closing it. Match on `$code`; `$detail` is bounded human text that never echoes frame
 * content, and is never matched on.
 */
final readonly class Refusal
{
    public function __construct(
        public RefusalCode $code,
        public string $detail,
    ) {
    }
}
