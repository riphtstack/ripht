<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Apps;
use Ripht\Boot;
use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/** Reports what the far process declares and carries: its apps, `main`'s secret keys, its config slice, its env calls. */
final readonly class ReportsChild implements Runnable
{
    /** @return array{pid: int, apps: ?list<string>, secretKeys: ?list<string>, config: mixed, envCalls: int} */
    public function __invoke(Context $context): array
    {
        $apps = method_exists($context, '__debugInfo') ? ($context->__debugInfo()['apps'] ?? null) : null;
        $carried = $context->carried();

        return [
            'pid' => getmypid() ?: 0,
            'apps' => $apps instanceof Apps ? $apps->names() : null,
            'secretKeys' => $apps instanceof Apps ? $apps->get(Apps::MAIN)?->secretKeys : null,
            'config' => $carried instanceof Boot ? $carried->config : null,
            'envCalls' => BootLog::$evaluations['nests:env'] ?? 0,
        ];
    }
}
