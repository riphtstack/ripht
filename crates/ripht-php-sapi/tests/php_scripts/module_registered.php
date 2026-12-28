<?php

declare(strict_types=1);

/**
 * Proves Ripht's PHP module reached the engine's module registry, from PHP's
 * own point of view rather than from a counter the host controls.
 *
 * `zend_observer_fcall_register()` can only run during a module MINIT, and
 * without a registered module there is no such window. A host-side counter can
 * say MINIT ran; only PHP can confirm the module is in the registry under the
 * expected name and version.
 */

$loaded = extension_loaded('ripht') ? 'yes' : 'no';
$version = phpversion('ripht');

echo 'loaded=', $loaded, "\n";
echo 'version=', $version === false ? 'none' : $version, "\n";
echo 'listed=', in_array('ripht', get_loaded_extensions(), true) ? 'yes' : 'no', "\n";
