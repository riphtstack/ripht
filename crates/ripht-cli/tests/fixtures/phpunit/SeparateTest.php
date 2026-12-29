<?php

declare(strict_types=1);

use PHPUnit\Framework\Attributes\RunInSeparateProcess;
use PHPUnit\Framework\TestCase;

final class SeparateTest extends TestCase
{
    #[RunInSeparateProcess]
    public function testRunsInAChild(): void
    {
        $this->assertSame(PHP_BINARY, getenv('RIPHT_EXPECTED_BINARY'));
        $this->ensureNewProcess();
    }

    #[RunInSeparateProcess]
    public function testChildrenDoNotShareState(): void
    {
        $this->ensureNewProcess();
    }

    /** Every test calls this, so the second one in a process fails. */
    private function ensureNewProcess(): void
    {
        $this->assertFalse(defined('RIPHT_SEPARATE_PROBE'));
        define('RIPHT_SEPARATE_PROBE', true);
    }
}
