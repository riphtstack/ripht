<?php

declare(strict_types=1);

/**
 * The child-boot bootstrap for Rust-owned forking. The re-exec'd sibling's `run_php`
 * runs THIS script (never a user script) with the inherited socket adopted as an
 * opaque reactor handle. It loads the library autoloader, then hands control to
 * {@see Ripht\Runtime\ForkChild}, which reads the parent's init frame off the socket,
 * runs the far `Runnable`, projects its `Completion` back, and hard-exits.
 *
 * The app's OWN autoloader (which resolves the comproot and `Runnable` classes) is a
 * spawn input carried in the init frame and required by `ForkChild` — this only needs
 * the `Ripht\` library on hand to read that frame.
 */

require __DIR__ . '/vendor/autoload.php';

exit(Ripht\Runtime\ForkChild::main());
