<?php

declare(strict_types=1);

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Contract\Context;
use Ripht\Fixtures\Adder;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\Completed;
use Ripht\Outcome\Threw;
use Ripht\Runtime\Runtime;

const RELEASE_CYCLES = 20_000;

final readonly class ForeignParallelWork
{
    public function __construct(private object $state) {}

    public function run(): int
    {
        return spl_object_id($this->state);
    }
}

$failures = [];
$assert = static function (bool $condition, string $label) use (&$failures): void {
    if (!$condition) {
        $failures[] = $label;
    }
};
$alive = static function (array $references): int {
    return count(array_filter($references, static fn (\WeakReference $reference): bool => $reference->get() !== null));
};
$automaticGc = gc_enabled();
gc_disable();

try {
    $normal = new Runtime(deterministic: true)->run(static function (Context $context) use ($assert): array {
        $references = [];
        $works = [];
        for ($index = 0; $index < RELEASE_CYCLES; $index++) {
            $state = new \stdClass();
            $references[] = \WeakReference::create($state);
            $works[] = static fn (): int => spl_object_id($state);
        }
        $results = $context->parallel($works, maxInFlight: 64);
        $assert(count(array_filter($results, static fn (mixed $result): bool => $result instanceof Completed)) === RELEASE_CYCLES, 'normal: every work completed');
        unset($state, $works, $results);

        return $references;
    });
    $assert($alive($normal) === 0, 'normal: all 20,000 captured values released with automatic GC disabled');

    $faulted = new Runtime(deterministic: true)->run(static function (Context $context) use ($assert): array {
        $references = [];
        $works = [];
        for ($index = 0; $index < RELEASE_CYCLES; $index++) {
            $state = new \stdClass();
            $references[] = \WeakReference::create($state);
            $works[] = static function () use ($state): never {
                throw new \DomainException('fault-' . spl_object_id($state));
            };
        }
        $results = $context->parallel($works, maxInFlight: 64);
        $assert($results[0] instanceof Threw, 'fault: the first work remains Threw');
        $assert(
            count(array_filter($results, static fn (mixed $result): bool => $result instanceof Threw || $result instanceof Cancelled)) === RELEASE_CYCLES,
            'fault: every work remains Threw or sibling-cancelled',
        );
        unset($state, $works, $results);

        return $references;
    });
    $assert($alive($faulted) === 0, 'fault: all 20,000 captured values released with automatic GC disabled');

    $foreign = new Runtime(deterministic: true)->run(static function (Context $context) use ($assert): array {
        $references = [];
        $works = [];
        for ($index = 0; $index < RELEASE_CYCLES; $index++) {
            $state = new \stdClass();
            $owner = new ForeignParallelWork($state);
            $references[] = \WeakReference::create($state);
            $references[] = \WeakReference::create($owner);
            $works[] = $owner->run(...);
        }
        $results = $context->parallel($works, maxInFlight: 64);
        $assert(count(array_filter($results, static fn (mixed $result): bool => $result instanceof Completed)) === RELEASE_CYCLES, 'foreign owner: every work completed');
        unset($state, $owner, $works, $results);

        return $references;
    });
    $assert($alive($foreign) === 0, 'foreign owner: all 20,000 callable owners and captured values released with automatic GC disabled');

    $prestart = new Runtime(deterministic: true)->run(static function (Context $context) use ($assert): array {
        $cancelled = $context->child();
        $cancelled->cancel();
        $references = [];
        $works = [];
        for ($index = 0; $index < 512; $index++) {
            $state = new \stdClass();
            $references[] = \WeakReference::create($state);
            $works[] = static fn (): int => spl_object_id($state);
        }
        $results = $cancelled->parallel($works, maxInFlight: 16);
        $assert(count(array_filter($results, static fn (mixed $result): bool => $result instanceof Cancelled)) === 512, 'prestart: every work remained cancelled without running');
        $assert($cancelled->parallel([]) === [], 'empty: no launch graph is created');
        unset($state, $works, $results);

        return $references;
    });
    $assert($alive($prestart) === 0, 'prestart: all never-run callbacks released with automatic GC disabled');

    $apps = Apps::single(new AppEntry(__DIR__ . '/fixtures/boot/app.php', config: ['factor' => 10]));
    $process = new Runtime(deterministic: true, apps: $apps)->run(static function (Context $context) use ($assert): array {
        $references = [];
        $works = [];
        for ($index = 0; $index < RELEASE_CYCLES; $index++) {
            $work = new Adder($index, 1);
            $references[] = \WeakReference::create($work);
            $works[] = $work;
        }
        $results = $context->parallelProcess($works, maxInFlight: 64);
        $assert(count(array_filter($results, static fn (mixed $result): bool => $result instanceof Completed)) === RELEASE_CYCLES, 'parallelProcess: every projected work completed');
        unset($work, $works, $results);

        return $references;
    });
    $assert($alive($process) === 0, 'parallelProcess: all 20,000 projected works released with automatic GC disabled');
} finally {
    if ($automaticGc) {
        gc_enable();
    }
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
