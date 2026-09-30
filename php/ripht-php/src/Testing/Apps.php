<?php

declare(strict_types=1);

namespace Ripht\Testing;

use Ripht\AppEntry;
use Ripht\Apps as DeclaredApps;
use Ripht\Boot;
use Ripht\Contract\Context;
use Ripht\Outcome\Completed;
use Ripht\Outcome\Refused;
use Ripht\Runtime\Runtime;

/**
 * Checks that an app's boot depends on nothing but its `Boot`. Run it in CI, once per
 * app, outside any running `Runtime`: it spawns fresh processes of its own.
 */
final class Apps
{
    /** How many env builds the growth probe runs after the first. */
    public const int BUILDS = 5;

    /**
     * Boot the named app in two fresh processes from the same `Boot` and compare the
     * registry manifest and the projected env value; a boot file that reads the clock,
     * a global, or any host state outside the `Boot` shows up as a difference. One of
     * the two processes then builds the env {@see BUILDS} more times and requires every
     * static property of the classes the boot loaded, the `$GLOBALS` keys, and memory
     * to stay put; state that grows on every build fails with the property named.
     *
     * @throws NotReproducible naming what differed or grew
     */
    public static function assertReproducible(DeclaredApps $apps, string $name, Boot $boot): void
    {
        $entry = $apps->get($name) ?? throw NotReproducible::unknownApp($name);
        $probe = static fn (int $builds): Probe => new Probe(
            path: $entry->path,
            buildFingerprint: $boot->buildFingerprint,
            cwd: $boot->cwd,
            envVars: $boot->envVars,
            config: $boot->config,
            os: $boot->os,
            arch: $boot->arch,
            builds: $builds,
        );

        $outcomes = [];
        new Runtime(apps: DeclaredApps::single(new AppEntry(__DIR__ . '/boot.php')))->run(
            static function (Context $context) use ($probe, &$outcomes): void {
                $outcomes = $context->parallelProcess([$probe(self::BUILDS), $probe(0)]);
            },
        );

        $reports = [];
        foreach ($outcomes as $outcome) {
            $report = $outcome instanceof Completed ? $outcome->value : null;
            if (!is_array($report)) {
                throw NotReproducible::crossingFailed(
                    $name,
                    match (true) {
                        $outcome instanceof Refused => "Refused({$outcome->reason})",
                        $outcome->ok => 'a value that is not a probe report',
                        default => $outcome->err(),
                    },
                );
            }
            if (is_string($report['refused'] ?? null)) {
                throw NotReproducible::bootRefused($name, $report['refused'], is_string($report['detail'] ?? null) ? $report['detail'] : null);
            }
            $reports[] = $report;
        }
        [$grown, $other] = $reports + [[], []];

        $difference = Projection::firstDifference($grown['manifest'] ?? null, $other['manifest'] ?? null, 'registry')
            ?? Projection::firstDifference($grown['env'] ?? null, $other['env'] ?? null, 'env');
        if ($difference !== null) {
            throw NotReproducible::differs($name, $difference);
        }

        $growth = $grown['growth'] ?? null;
        if (is_array($growth) && is_string($growth['subject'] ?? null) && is_string($growth['detail'] ?? null)) {
            throw NotReproducible::grew($name, $growth['subject'], $growth['detail']);
        }
    }
}
