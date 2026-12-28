<?php

declare(strict_types=1);

/** Reports engine-level configuration as the script sees it. */
echo "sapi:          " . php_sapi_name() . "\n";
echo "memory_limit:  " . ini_get('memory_limit') . "\n";
echo "html_errors:   " . ini_get('html_errors') . "\n";
echo "per-request:   " . ini_get('user_agent') . "\n";
