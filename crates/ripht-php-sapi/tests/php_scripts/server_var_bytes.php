<?php

declare(strict_types=1);

echo array_key_exists('X', $_SERVER) ? bin2hex($_SERVER['X']) : 'missing', '|';
var_export(($_SERVER['X'] ?? null) === "a\0b");
