<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/**
 * ELEMENTS — building a render-intent, non-Consumer. A tool states its output as a tree of Element
 * VALUES — headings, a table, and the interactive widgets (spinner, progress, input, choice list) —
 * and the lib encodes it to the versioned wire the Rust engine decodes and draws. PHP emits reified
 * state; it never builds a byte, a glyph, or a color. Runnable now: the encoding is pure.
 *
 * Run (from the ripht-php-console crate root):
 *   ~/.ripht/php/bin/php php/examples/elements.php
 *   composer -d php run example:elements
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Render\ChoiceList;
use Ripht\Console\Render\Column;
use Ripht\Console\Render\Heading;
use Ripht\Console\Render\InputField;
use Ripht\Console\Render\Level;
use Ripht\Console\Render\Progress;
use Ripht\Console\Render\Spinner;
use Ripht\Console\Render\Status;
use Ripht\Console\Render\StatusEmphasis;
use Ripht\Console\Render\Table;
use Ripht\Console\Render\Text;
use Ripht\Console\Render\Tone;
use Ripht\Console\Render\Wire;

/**
 * @return array{v: int, elements: list<array<string, mixed>>}
 */
function elements_demo(): array
{
    $tree = [
        new Heading('Runtime', Level::Title),
        new Status(Tone::Success, 'ready', 'php 8.5.10', StatusEmphasis::Marker),
        new Table(
            [new Column('extension'), Column::alignedEnd('size')],
            [[new Text('swoole'), new Text('2.1M')], [new Text('pdo'), new Text('0.4M')]],
            0,
        ),
        new Spinner('building the runtime store', 3),
        new Progress('downloading', 0.42),
        new InputField('project name', 'grace', 5, false),
        new ChoiceList('pick a driver', ['mysql', 'pgsql', 'sqlite'], 1, null),
    ];

    // The versioned wire the Rust engine decodes (destructively, refusing anything it does not know).
    return Wire::encode($tree);
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(elements_demo(), JSON_PRETTY_PRINT), "\n";
}
