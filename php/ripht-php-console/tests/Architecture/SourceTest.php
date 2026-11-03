<?php

declare(strict_types=1);

namespace Ripht\Console\Tests\Architecture;

use PHPUnit\Framework\Attributes\CoversNothing;
use PHPUnit\Framework\TestCase;

#[CoversNothing]
final class SourceTest extends TestCase
{
    public function testPhpFilesUseStrictTypesAndNoLineComments(): void
    {
        $files = [];
        foreach (['src', 'tests', 'examples', 'tools'] as $directory) {
            $iterator = new \RecursiveIteratorIterator(
                new \RecursiveDirectoryIterator(__DIR__ . "/../../{$directory}", \FilesystemIterator::SKIP_DOTS),
            );
            foreach ($iterator as $file) {
                if ($file instanceof \SplFileInfo && $file->isFile() && $file->getExtension() === 'php') {
                    $files[] = $file->getPathname();
                }
            }
        }
        self::assertNotEmpty($files);

        foreach ($files as $file) {
            $source = file_get_contents($file);
            self::assertIsString($source);
            self::assertStringContainsString('declare(strict_types=1);', $source, $file);
            foreach (token_get_all($source) as $token) {
                if (is_array($token) && $token[0] === T_COMMENT) {
                    self::assertFalse(str_starts_with(ltrim($token[1]), '//'), $file);
                }
            }
        }
    }
}
