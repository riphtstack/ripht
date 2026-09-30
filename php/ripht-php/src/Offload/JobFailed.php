<?php

declare(strict_types=1);

namespace Ripht\Offload;

/**
 * An offload job returned an error. The job ran and refused its input; this is the job's
 * answer, not a host failure, so supervision settles it as `Threw`.
 */
final class JobFailed extends \RuntimeException
{
    private function __construct(
        private(set) string $job,
        string $message,
    ) {
        parent::__construct($message);
    }

    /** `$job` answered with the error `$message`. */
    public static function withMessage(string $job, string $message): self
    {
        return new self(
            job: $job,
            message: "offload job {$job} failed: {$message}",
        );
    }
}
