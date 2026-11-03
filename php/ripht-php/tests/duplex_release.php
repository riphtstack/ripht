<?php

declare(strict_types=1);

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Duplex;
use Ripht\Duplex\Policy;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $condition, string $label) use (&$failures): void {
    if (!$condition) {
        $failures[] = $label;
    }
};
$cycles = (int) (getenv('RIPHT_DUPLEX_RELEASE_CYCLES') ?: 200);
$automaticGc = gc_enabled();
gc_disable();
$replacementToken = new \stdClass();
$replacementReference = \WeakReference::create($replacementToken);

try {
    new Runtime()->run(static function (Context $context) use ($assert, $cycles, $replacementToken): void {
        $closeOrder = [];
        $hookStarted = false;
        $finished = Duplex::open($context, 'echo', Policy::lossless());
        $finished->onClose(static function () use (&$closeOrder, &$hookStarted): void {
            $closeOrder[] = 'hook-start';
            $hookStarted = true;
            Time::sleepNanoseconds(1_000_000);
            $closeOrder[] = 'hook-end';
        });
        $context->spawn(static function () use ($finished, &$hookStarted, $replacementToken): void {
            while (!$hookStarted) {
                Time::sleepNanoseconds(0);
            }
            $finished->onClose(static function () use ($replacementToken): void {
                assert($replacementToken instanceof \stdClass);
            });
        });
        $finished->emit('events=0 drain_us=0');
        $finished->finish();
        $closeOrder[] = 'finish-returned';
        $assert(
            $closeOrder === ['hook-start', 'hook-end', 'finish-returned'],
            'finish resumes only after a yielding close hook completes',
        );
        $assert($finished->takeClosedBy() === null, 'takeClosedBy is ready when finish returns');

        for ($index = 0; $index < $cycles; $index++) {
            $created = null;
            $closed = false;
            $observed = null;
            $duplex = Duplex::open($context, 'echo', Policy::lossless());
            $duplexReference = \WeakReference::create($duplex);
            $duplex->onEvent(static function () use (&$created): never {
                $created = new \DomainException('duplex-release');

                throw $created;
            });
            $duplex->onClose(static function () use (&$closed, &$observed, $duplex): void {
                $observed = $duplex->closedBy();
                $closed = true;
            });
            $duplex->emit('events=0 drain_us=0');
            while (!$closed) {
                Time::sleepNanoseconds(1);
            }

            $closedBy = $duplex->closedBy();
            $assert($observed === $created, "cycle {$index}: the close hook observes the original throwable");
            $assert($closedBy === $created, "cycle {$index}: closedBy keeps the original throwable");
            $assert($duplex->closedBy() === $closedBy, "cycle {$index}: repeated observers see the same throwable");
            $taken = $duplex->takeClosedBy();
            $assert($taken === $created, "cycle {$index}: takeClosedBy transfers the original throwable");
            $errorReference = \WeakReference::create($taken);
            unset($taken, $closedBy, $created, $observed, $duplex);
            $assert($errorReference->get() === null, "cycle {$index}: the transferred throwable graph released without cycle collection");
            $assert($duplexReference->get() === null, "cycle {$index}: the duplex graph released without cycle collection");
        }
    });
    unset($replacementToken);
    $assert($replacementReference->get() === null, 'a close hook replaced during teardown is released');
} finally {
    if ($automaticGc) {
        gc_enable();
    }
}

echo json_encode(['ok' => $failures === [], 'cycles' => $cycles, 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
