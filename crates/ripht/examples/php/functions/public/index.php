<?php

declare(strict_types=1);

use function Pine\Pumps\Native\part_number;
use function Pine\Pumps\Native\slugify;

$pumps = new PDO('sqlite::memory:');
$pumps->exec('CREATE TABLE pumps (model TEXT NOT NULL, revision INTEGER)');
$pumps->exec("INSERT INTO pumps VALUES ('Deep Well 400', 3), ('Sump Pro', NULL)");

foreach ($pumps->query('SELECT model, revision FROM pumps ORDER BY model') as $pump) {
    $slug = slugify($pump['model']);
    echo $pump['revision'] === null ? part_number($slug) : part_number($slug, $pump['revision']), "\n";
}

echo function_exists('PINE\PUMPS\NATIVE\SLUGIFY') ? 'found' : 'missing', "\n";
