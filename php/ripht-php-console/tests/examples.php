<?php

declare(strict_types=1);

require_once __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\Wire;

$examples = [
    'cancellation',
    'concurrent_prompts',
    'confirm',
    'elements',
    'input',
    'multiselect',
    'number',
    'password',
    'path',
    'progress',
    'render_modes',
    'select',
    'spinner',
    'theming',
    'tree',
];

$failures = [];
foreach ($examples as $example) {
    require_once __DIR__ . "/../examples/{$example}.php";
    $builder = "Ripht\\Console\\Examples\\{$example}_demo";
    $elements = $builder();
    if (!array_is_list($elements)) {
        $failures[] = "{$example}: the builder did not return a list";

        continue;
    }
    foreach ($elements as $element) {
        if (!$element instanceof Element) {
            $failures[] = "{$example}: the builder returned a non-element";

            continue 2;
        }
    }
    Wire::encode($elements);
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
