<?php

declare(strict_types=1);

/*
 * Every prompt that reads Ctrl-C interrupts its scope, and an uncaught interrupt ends the process quietly
 * with status 130. Run with a prompt name, this file opens that prompt in a capture session and presses
 * Ctrl-C. Run with none, it runs itself once per prompt and reports each child's status and output.
 */

require __DIR__ . '/../../../vendor/autoload.php';

use Ripht\Console\Contract\Console;
use Ripht\Console\Prompt\Choice;
use Ripht\Console\Prompt\Confirm;
use Ripht\Console\Prompt\Input;
use Ripht\Console\Prompt\MultiSelect;
use Ripht\Console\Prompt\Number;
use Ripht\Console\Prompt\Path;
use Ripht\Console\Prompt\Select;
use Ripht\Console\Prompt\Tree;
use Ripht\Console\Prompt\TreeItem;
use Ripht\Console\Session\Capture;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/** @var array<string, \Closure(Console, Context): mixed> $prompts */
$prompts = [
    'confirm' => static fn (Console $console, Context $ctx): mixed => new Confirm($console, 'Sure?')->run($ctx),
    'input' => static fn (Console $console, Context $ctx): mixed => new Input($console, 'Name')->run($ctx),
    'multiselect' => static fn (Console $console, Context $ctx): mixed => new MultiSelect($console, 'Pick', [new Choice('a', 1), new Choice('b', 2)])->run($ctx),
    'number' => static fn (Console $console, Context $ctx): mixed => new Number($console, 'Count')->run($ctx),
    'path' => static fn (Console $console, Context $ctx): mixed => new Path($console, 'File', static fn (string $typed): array => [])->run($ctx),
    'select' => static fn (Console $console, Context $ctx): mixed => new Select($console, 'Pick', [new Choice('a', 1), new Choice('b', 2)])->run($ctx),
    'tree' => static fn (Console $console, Context $ctx): mixed => new Tree($console, [new TreeItem('a', 1), new TreeItem('b', 2)])->run($ctx),
];

$name = $argv[1] ?? null;
if (is_string($name)) {
    new Runtime()->run(static function (Context $c) use ($prompts, $name): void {
        Capture::session($c, 40, 10, null, static function (Context $ctx, Capture $capture) use ($prompts, $name): void {
            $ctx->spawn(static function (Context $presser) use ($capture): void {
                $capture->press(new KeyEvent(null, 'c', ctrl: true));
            });
            $prompts[$name]($capture->console(), $ctx);
        });
    });

    exit(0);
}

$children = [];
foreach (array_keys($prompts) as $prompt) {
    $process = proc_open([__DIR__ . '/../../../bin/ripht', 'run', __FILE__, $prompt], [0 => ['file', '/dev/null', 'r'], 1 => ['pipe', 'w'], 2 => ['pipe', 'w']], $pipes);
    if (!is_resource($process)) {
        $children[$prompt] = ['status' => -1, 'output' => 'failed to start child'];
        continue;
    }
    $output = stream_get_contents($pipes[1]) . stream_get_contents($pipes[2]);
    fclose($pipes[1]);
    fclose($pipes[2]);
    $children[$prompt] = ['status' => proc_close($process), 'output' => substr((string) $output, 0, 200)];
}
echo 'RESULT:' . json_encode($children) . "\n";
