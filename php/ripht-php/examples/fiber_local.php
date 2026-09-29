<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * FIBER-LOCAL STATE — a request id and a log collector that code deep in a request
 * reads without either being passed down. Two requests run concurrently; each binds
 * its id with `Key::with()` and starts its own collector, and every fiber the request
 * spawns inherits both: the id by value, the collector as one shared cell. Neither
 * request ever sees the other's id or lines. No statics, no locator — only code
 * holding the `RequestLocals` object can read them.
 *
 * Run (from php/ripht-php):
 *   bin/ripht run examples/fiber_local.php
 *   composer run example:fiber_local
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Local\Inheritance;
use Ripht\Local\Key;
use Ripht\Local\Slot;
use Ripht\Runtime\Runtime;
use Ripht\Time;

/**
 * The keys a request's code shares. PHP refuses `new` in a class constant, so keys live
 * in properties (or namespaced constants); the property form carries the value type to
 * static analysis.
 */
final class RequestLocals
{
    /** @var Slot<list<string>> */
    private(set) Slot $log;

    /** @param Key<string> $requestId */
    public function __construct(
        private(set) Key $requestId = new Key(Inheritance::Inherit),
    ) {
        $this->log = new Slot(self::emptyLog(...), Inheritance::Inherit);
    }

    /**
     * Run one request: bind its id, start its collector in this fiber so the fibers it
     * spawns share that collector rather than a caller's, and return what was logged.
     *
     * @param \Closure(): void $body
     * @return list<string>
     */
    public function request(string $id, \Closure $body): array
    {
        return $this->requestId->with($id, function () use ($body): array {
            $this->log->set([]);
            $body();

            return $this->log->get();
        });
    }

    /** Append a line tagged with the current request's id. */
    public function note(string $event): void
    {
        $this->log->set([...$this->log->get(), "{$this->requestId->get()}: {$event}"]);
    }

    /** @return list<string> */
    private static function emptyLog(): array
    {
        return [];
    }
}

/**
 * @return array{requests: array{req-1: list<string>, req-2: list<string>}, mixed: bool}
 */
function fiber_local_demo(): array
{
    $locals = new RequestLocals();

    /**
     * A handler that fans out; the subtasks log without being handed the id or the log.
     *
     * @return list<string>
     */
    $handle = static function (Context $x, string $id) use ($locals): array {
        return $locals->request($id, static function () use ($x, $locals): void {
            $locals->note('start');
            $x->parallel([
                static function () use ($locals): void {
                    Time::sleep(0.002);
                    $locals->note('loaded profile');
                },
                static function () use ($locals): void {
                    Time::sleep(0.001);
                    $locals->note('loaded orders');
                },
            ]);
            $locals->note('done');
        });
    };

    $requests = ['req-1' => [], 'req-2' => []];
    new Runtime()->run(static function (Context $c) use ($handle, &$requests): void {
        $c->parallel([
            static function (Context $x) use ($handle, &$requests): void {
                $requests['req-1'] = $handle($x, 'req-1');
            },
            static function (Context $x) use ($handle, &$requests): void {
                $requests['req-2'] = $handle($x, 'req-2');
            },
        ]);
    });

    $mixed = false;
    foreach ($requests as $id => $lines) {
        foreach ($lines as $line) {
            $mixed = $mixed || !str_starts_with($line, "{$id}: ");
        }
    }

    return ['requests' => $requests, 'mixed' => $mixed];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(fiber_local_demo(), JSON_PRETTY_PRINT), "\n";
}
