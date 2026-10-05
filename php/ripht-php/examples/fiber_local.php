<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * FIBER-LOCAL STATE — code deep in a request reads the request it runs for, and a computation
 * learns which tracker its reads report to, without either being passed down.
 *
 * A `Request` is `Shared`: bound once per request, it is kept by every fiber the request
 * spawns, and since it is one object those fibers append to one log. Two requests run
 * concurrently and neither sees the other's id or lines. A `Tracker` is `Unshared`: a fiber
 * spawned while it is bound starts with no tracker, so a read made there is never recorded
 * against it. The class is the key, the record belongs to the run's scheduler, and nothing
 * is static.
 *
 * Run (from php/ripht-php):
 *   bin/ripht run examples/fiber_local.php
 *   composer run example:fiber_local
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Local\Shared;
use Ripht\Local\Unshared;
use Ripht\Runtime\Runtime;
use Ripht\Time;

final class Request
{
    use Shared;

    /** @var list<string> */
    private(set) array $log = [];

    public function __construct(
        private(set) string $id,
    ) {}

    /** Append a line tagged with the current request's id. */
    public static function note(string $event): void
    {
        $request = self::current();
        if ($request !== null) {
            $request->log[] = "{$request->id}: {$event}";
        }
    }
}

final class Tracker
{
    use Unshared;

    /** @var list<string> */
    private(set) array $reads = [];

    /** Report a read to the tracker bound in this fiber, if one is. */
    public static function read(string $name): string
    {
        $tracker = self::current();
        if ($tracker !== null) {
            $tracker->reads[] = $name;
        }

        return $name;
    }
}

/**
 * @return array{requests: array{req-1: list<string>, req-2: list<string>}, mixed: bool, tracked: list<string>}
 */
function fiber_local_demo(): array
{
    /**
     * A handler that fans out; the subtasks log without being handed the request.
     *
     * @return list<string>
     */
    $handle = static function (Context $x, string $id): array {
        $request = new Request($id);
        $request->bound(static function () use ($x): void {
            Request::note('start');
            $x->parallel([
                static function (): void {
                    Time::sleep(0.002);
                    Request::note('loaded profile');
                },
                static function (): void {
                    Time::sleep(0.001);
                    Request::note('loaded orders');
                },
            ]);
            Request::note('done');
        });

        return $request->log;
    };

    $requests = ['req-1' => [], 'req-2' => []];
    $tracker = new Tracker();
    new Runtime()->run(static function (Context $c) use ($handle, $tracker, &$requests): void {
        $c->parallel([
            static function (Context $x) use ($handle, &$requests): void {
                $requests['req-1'] = $handle($x, 'req-1');
            },
            static function (Context $x) use ($handle, &$requests): void {
                $requests['req-2'] = $handle($x, 'req-2');
            },
        ]);
        $tracker->bound(static function () use ($c): void {
            Tracker::read('price');
            $c->parallel([static fn (): string => Tracker::read('read in a spawned fiber')]);
        });
    });

    $mixed = false;
    foreach ($requests as $id => $lines) {
        foreach ($lines as $line) {
            $mixed = $mixed || !str_starts_with($line, "{$id}: ");
        }
    }

    return ['requests' => $requests, 'mixed' => $mixed, 'tracked' => $tracker->reads];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(fiber_local_demo(), JSON_PRETTY_PRINT), "\n";
}
