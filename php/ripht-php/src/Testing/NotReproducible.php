<?php

declare(strict_types=1);

namespace Ripht\Testing;

/**
 * An app whose boot is not reproducible. `subject` names what differed: a path into the
 * registry manifest or the env value (`registry.…`, `env.…`), a static property
 * (`Class::$property`), a `$GLOBALS` key, or `memory`.
 */
final class NotReproducible extends \LogicException
{
    private function __construct(
        public readonly string $app,
        public readonly string $subject,
        string $message,
    ) {
        parent::__construct($message);
    }

    public static function differs(string $app, string $subject): self
    {
        return new self($app, $subject, "app {$app} is not reproducible: {$subject} differs between two fresh processes booted from one Boot");
    }

    public static function grew(string $app, string $subject, string $detail): self
    {
        return new self($app, $subject, "app {$app} grows on every env build: {$subject} {$detail}");
    }

    public static function unknownApp(string $app): self
    {
        return new self($app, 'app', "app {$app} is not declared");
    }

    public static function bootRefused(string $app, string $reason, ?string $detail): self
    {
        $suffix = $detail === null ? '' : ": {$detail}";

        return new self($app, 'boot', "app {$app} did not boot in a fresh process ({$reason}){$suffix}");
    }

    public static function crossingFailed(string $app, string $outcome): self
    {
        return new self($app, 'crossing', "the probe for app {$app} did not complete: {$outcome}");
    }
}
