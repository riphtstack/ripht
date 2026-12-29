<?php

declare(strict_types=1);

try {
    ripht_recursive_panic();
} catch (Error $error) {
    echo $error->getMessage(), ':', ripht_after_recursive_panic();
}
