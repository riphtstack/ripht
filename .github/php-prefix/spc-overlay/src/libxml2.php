<?php

declare(strict_types=1);

namespace Ripht\SpcOverlay;

use StaticPHP\Attribute\Package\BuildFor;
use StaticPHP\Attribute\Package\Library;
use StaticPHP\Package\LibraryPackage;
use StaticPHP\Runtime\Executor\UnixCMakeExecutor;

/**
 * libxml2 on Linux against glibc's built-in iconv.
 *
 * CMake's FindIconv detects glibc iconv as built in, so `Iconv_IS_BUILT_IN` is left to it, and
 * `libxml-2.0.pc` keeps no `-liconv`: glibc ships no `libiconv`.
 */
#[Library('libxml2')]
final class libxml2
{
    #[BuildFor('Linux')]
    public function buildForLinux(LibraryPackage $lib): void
    {
        UnixCMakeExecutor::create($lib)
            ->addConfigureArgs(
                '-DLIBXML2_WITH_ICONV=ON',
                '-DLIBXML2_WITH_ZLIB=ON',
                "-DZLIB_LIBRARY={$lib->getLibDir()}/libz.a",
                "-DZLIB_INCLUDE_DIR={$lib->getIncludeDir()}",
                '-DLIBXML2_WITH_LZMA=ON',
                '-DLIBXML2_WITH_ICU=OFF',
                '-DLIBXML2_WITH_PYTHON=OFF',
                '-DLIBXML2_WITH_PROGRAMS=OFF',
                '-DLIBXML2_WITH_TESTS=OFF',
            )
            ->build();
    }
}
