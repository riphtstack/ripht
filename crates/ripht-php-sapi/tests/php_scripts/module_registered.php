<?php

declare(strict_types=1);

// What PHP reports about Ripht's own module.
$loaded = extension_loaded('ripht') ? 'yes' : 'no';
$version = phpversion('ripht');

echo 'loaded=', $loaded, "\n";
echo 'version=', $version === false ? 'none' : $version, "\n";
echo 'listed=', in_array('ripht', get_loaded_extensions(), true) ? 'yes' : 'no', "\n";
