<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;
use Ripht\Registry;

/**
 * Reports what a fork child can see of the fingerprint secret, and whether a wire minted
 * in the root verifies here. The child can never read the secret itself, so it reports
 * the environment keys instead: the process env from `getenv()` and the `envVars` of the
 * `ReproducingFacts` its comproot received. A root wire that rehydrates in the child
 * proves the secret reached the child through the host, not through the environment.
 */
final readonly class ReportsSecretEnv implements Runnable
{
    /**
     * @param array{v: int, class: class-string, args: array<string, mixed>, id: string, caps: list<string>, fp: string} $wire
     *        a wire minted in the root from {@see FingerprintWire::doc()}
     */
    public function __construct(
        public array $wire,
    ) {}

    /**
     * @return array{pid: int, secretEnv: string|false, envKeys: list<string>, factsKeys: list<string>, verified: bool}
     */
    public function __invoke(Context $context): array
    {
        $registry = new Registry();
        $registry->declare(FingerprintDoc::class);

        return [
            'pid' => getmypid() ?: 0,
            'secretEnv' => getenv('RIPHT_FP_SECRET'),
            'envKeys' => array_map(strval(...), array_keys(getenv())),
            'factsKeys' => array_map(strval(...), array_keys(ConfigEnv::of($context)->facts->envVars)),
            'verified' => $registry->rehydrate($this->wire) instanceof FingerprintDoc,
        ];
    }
}
