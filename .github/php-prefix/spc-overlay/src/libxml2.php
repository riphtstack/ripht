<?php

declare(strict_types=1);

namespace Ripht\SpcOverlay;

use StaticPHP\Attribute\Package\BuildFor;
use StaticPHP\Attribute\Package\Library;
use StaticPHP\Package\LibraryPackage;
use StaticPHP\Runtime\Executor\UnixCMakeExecutor;
use StaticPHP\Util\FileSystem;

use function cmake_boolean_args, shell;

/**
 * libxml2 against the system iconv: glibc's on Linux, the macOS SDK's libiconv on macOS.
 *
 * On Linux CMake's FindIconv detects glibc iconv as built in, so `Iconv_IS_BUILT_IN` is left to
 * it and `libxml-2.0.pc` names no `-liconv`. On macOS the toolchain file confines library and
 * header searches to the buildroot, so the SDK's iconv is named explicitly.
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

    #[BuildFor('Darwin')]
    public function buildForDarwin(LibraryPackage $lib): void
    {
        $sdk = shell()->execWithResult('xcrun --show-sdk-path', false)[1][0];
        UnixCMakeExecutor::create($lib)
            ->optionalPackage(
                'zlib',
                '-DLIBXML2_WITH_ZLIB=ON ' .
                "-DZLIB_LIBRARY={$lib->getLibDir()}/libz.a " .
                "-DZLIB_INCLUDE_DIR={$lib->getIncludeDir()}",
                '-DLIBXML2_WITH_ZLIB=OFF',
            )
            ->optionalPackage('xz', ...cmake_boolean_args('LIBXML2_WITH_LZMA'))
            ->addConfigureArgs(
                '-DLIBXML2_WITH_ICONV=ON',
                "-DIconv_INCLUDE_DIR={$sdk}/usr/include",
                "-DIconv_LIBRARY={$sdk}/usr/lib/libiconv.tbd",
                '-DLIBXML2_WITH_ICU=OFF',
                '-DLIBXML2_WITH_PYTHON=OFF',
                '-DLIBXML2_WITH_PROGRAMS=OFF',
                '-DLIBXML2_WITH_TESTS=OFF',
            )
            ->build();

        $pcFile = "{$lib->getLibDir()}/pkgconfig/libxml-2.0.pc";
        FileSystem::replaceFileStr($pcFile, '-lxml2 -liconv', '-lxml2');
        FileSystem::replaceFileStr($pcFile, '-lxml2', '-lxml2 -liconv');
    }
}
