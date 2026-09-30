<?php

declare(strict_types=1);

namespace Ripht\Testing;

use Ripht\App;
use Ripht\Boot;
use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Outcome\Refused;
use Ripht\Runtime\BootFile;

/**
 * Boots one app in the process it runs in and reports what the boot produced: the
 * registry manifest and the projected env value, built from the `Boot` it carries. With
 * `builds` above zero it then builds the env that many more times and reports the first
 * piece of state that changed: a static property of a class the boot loaded, a
 * `$GLOBALS` key, or memory beyond {@see MEMORY_BOUND}.
 */
final readonly class Probe implements Runnable
{
    /** Bytes the env builds may retain in total before the probe reports growth. */
    public const int MEMORY_BOUND = 64 * 1024;

    /**
     * @param array<string, string> $envVars
     * @param array<string, mixed> $config
     */
    public function __construct(
        public string $path,
        public string $buildFingerprint,
        public string $cwd,
        public array $envVars,
        public array $config,
        public string $os,
        public string $arch,
        public int $builds,
    ) {}

    /**
     * @return array{refused: ?string, detail: ?string, manifest: mixed, env: mixed, growth: ?array{subject: string, detail: string}}
     */
    public function __invoke(Context $context): array
    {
        $globals = array_keys($GLOBALS);
        $classes = get_declared_classes();
        $app = BootFile::load($this->path, $this->boot());
        if ($app instanceof Refused) {
            return ['refused' => $app->reason, 'detail' => BootFile::fault($this->path), 'manifest' => null, 'env' => null, 'growth' => null];
        }
        $env = Projection::of(($app->env)($this->boot(), null));

        return [
            'refused' => null,
            'detail' => null,
            'manifest' => $app->registry->manifest(),
            'env' => $env,
            'growth' => $this->builds > 0 ? $this->growth($app, array_values(array_diff(get_declared_classes(), $classes)), $globals) : null,
        ];
    }

    private function boot(): Boot
    {
        return new Boot(
            buildFingerprint: $this->buildFingerprint,
            cwd: $this->cwd,
            envVars: $this->envVars,
            config: $this->config,
            os: $this->os,
            arch: $this->arch,
        );
    }

    /**
     * Build the env `builds` more times from fresh `Boot` values, after the first build
     * has loaded what it needs, and report the first state that changed.
     *
     * @param list<class-string> $classes the classes the boot and the first build loaded
     * @param list<int|string> $globals the `$GLOBALS` keys before the boot
     * @return ?array{subject: string, detail: string}
     */
    private function growth(App $app, array $classes, array $globals): ?array
    {
        $statics = self::statics($classes);
        gc_collect_cycles();
        $memory = memory_get_usage();
        for ($build = 0; $build < $this->builds; $build++) {
            ($app->env)($this->boot(), null);
        }
        gc_collect_cycles();
        $retained = memory_get_usage() - $memory;

        foreach (self::statics($classes) as $property => $hash) {
            if (($statics[$property] ?? null) !== $hash) {
                return ['subject' => $property, 'detail' => "changed across {$this->builds} env builds"];
            }
        }
        $added = array_diff(array_keys($GLOBALS), $globals);
        if ($added !== []) {
            return ['subject' => '$GLOBALS[' . implode(', ', $added) . ']', 'detail' => 'was added by the boot'];
        }
        if ($retained > self::MEMORY_BOUND) {
            return ['subject' => 'memory', 'detail' => "retained {$retained} bytes across {$this->builds} env builds"];
        }

        return null;
    }

    /**
     * A hash of every static property each class declares, keyed `Class::$property`.
     *
     * @param list<class-string> $classes
     * @return array<string, string>
     */
    private static function statics(array $classes): array
    {
        $hashes = [];
        foreach ($classes as $class) {
            foreach (new \ReflectionClass($class)->getProperties(\ReflectionProperty::IS_STATIC) as $property) {
                if ($property->getDeclaringClass()->getName() !== $class) {
                    continue;
                }
                $hashes["{$class}::\${$property->getName()}"] = $property->isInitialized()
                    ? hash('xxh128', serialize(Projection::of($property->getValue())))
                    : 'uninitialized';
            }
        }

        return $hashes;
    }
}
