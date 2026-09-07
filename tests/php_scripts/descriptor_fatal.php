<?php
echo 'before-fatal';
$soak = [];
while (true) {
    $soak[] = str_repeat('x', 1024);
}
