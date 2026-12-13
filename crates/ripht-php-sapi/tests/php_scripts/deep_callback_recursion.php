<?php

function descend(int $depth): array
{
    return array_map('descend', [$depth + 1]);
}

try {
    descend(0);
} catch (Error $error) {
    echo $error->getMessage();
}
