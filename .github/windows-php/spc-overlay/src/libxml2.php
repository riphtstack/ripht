<?php

declare(strict_types=1);

namespace Ripht\SpcWindowsOverlay;

use StaticPHP\Attribute\Package\BuildFor;
use StaticPHP\Attribute\Package\Library;
use StaticPHP\Package\LibraryPackage;
use StaticPHP\Runtime\Executor\WindowsCMakeExecutor;
use StaticPHP\Util\FileSystem;

/**
 * libxml2 for Windows without iconv: the Windows iconv static-php-cli builds is
 * GNU libiconv, an LGPL library a release does not link.
 */
#[Library('libxml2')]
final class libxml2
{
    #[BuildFor('Windows')]
    public function buildForWindows(LibraryPackage $lib): void
    {
        WindowsCMakeExecutor::create($lib)
            ->addConfigureArgs(
                '-DLIBXML2_WITH_ICONV=OFF',
                '-DLIBXML2_WITH_ZLIB=ON',
                '-DLIBXML2_WITH_PYTHON=OFF',
                '-DLIBXML2_WITH_LZMA=OFF',
                '-DLIBXML2_WITH_PROGRAMS=OFF',
                '-DLIBXML2_WITH_TESTS=OFF',
            )
            ->build();
        FileSystem::copy("{$lib->getLibDir()}\\libxml2s.lib", "{$lib->getLibDir()}\\libxml2_a.lib");
    }
}
