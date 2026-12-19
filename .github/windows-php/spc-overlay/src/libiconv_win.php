<?php

declare(strict_types=1);

namespace Ripht\SpcWindowsOverlay;

use StaticPHP\Attribute\Package\BuildFor;
use StaticPHP\Attribute\Package\Library;
use StaticPHP\Package\LibraryPackage;
use StaticPHP\Util\FileSystem;

use function cmd, file_put_contents;

/**
 * win-iconv as a static /MT library, compiled from win_iconv.c alone so it never loads
 * an iconv DLL (its CMake build defines USE_LIBICONV_DLL).
 *
 * PHP's ext/iconv on Windows assumes GNU libiconv and reads `_libiconv_version`; win-iconv
 * has no version, so it is 0 and ICONV_VERSION reads "0.0".
 */
#[Library('libiconv-win')]
final class libiconv_win
{
    #[BuildFor('Windows')]
    public function build(LibraryPackage $lib): void
    {
        $source = $lib->getSourceDir();
        file_put_contents("{$source}\\ripht_libiconv_version.c", "int _libiconv_version = 0;\n");
        cmd()->cd($source)
            ->exec('cl /nologo /c /MT /O2 /DNDEBUG win_iconv.c ripht_libiconv_version.c')
            ->exec('lib /nologo /OUT:libiconv_a.lib win_iconv.obj ripht_libiconv_version.obj');

        FileSystem::createDir($lib->getLibDir());
        FileSystem::createDir($lib->getIncludeDir());
        FileSystem::copy("{$source}\\libiconv_a.lib", "{$lib->getLibDir()}\\libiconv_a.lib");
        FileSystem::copy("{$source}\\iconv.h", "{$lib->getIncludeDir()}\\win_iconv.h");
        file_put_contents("{$lib->getIncludeDir()}\\iconv.h", <<<'C'
            /* win-iconv's iconv.h, and the libiconv version PHP's ext/iconv reads. */
            #include "win_iconv.h"
            #ifdef __cplusplus
            extern "C" {
            #endif
            extern int _libiconv_version;
            #ifdef __cplusplus
            }
            #endif

            C);
    }
}
