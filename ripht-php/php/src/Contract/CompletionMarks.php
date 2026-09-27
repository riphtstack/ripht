<?php

declare(strict_types=1);

namespace Ripht\Contract;

/** The identity + monotonic marks every Completion variant carries. */
trait CompletionMarks
{
    public function identity(): ?string
    {
        return $this->identity;
    }

    public function startedNs(): int
    {
        return $this->startedNs;
    }

    public function endedNs(): int
    {
        return $this->endedNs;
    }
}
