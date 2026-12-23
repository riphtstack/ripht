<?php

declare(strict_types=1);

namespace Ripht\SpcOverlay;

use StaticPHP\Attribute\Package\BuildFor;
use StaticPHP\Attribute\Package\Library;
use StaticPHP\Package\LibraryPackage;
use StaticPHP\Runtime\Executor\UnixAutoconfExecutor;

#[Library('sqlite')]
final class sqlite
{
    #[BuildFor('Darwin')]
    #[BuildFor('Linux')]
    public function buildUnix(LibraryPackage $lib): void
    {
        // SQLite's Autosetup accepts PIC as a compiler flag.
        UnixAutoconfExecutor::create($lib)
            ->removeConfigureArgs('--with-pic', '--enable-pic')
            ->appendEnv([
                'CFLAGS' => '-fPIC -DSQLITE_ENABLE_COLUMN_METADATA=1 -DSQLITE_ENABLE_FTS4 -DSQLITE_ENABLE_FTS5'
                    . ' -DSQLITE_ENABLE_RTREE -DSQLITE_ENABLE_GEOPOLY -DSQLITE_ENABLE_DBSTAT_VTAB',
            ])
            ->configure()
            ->make('install-lib install-headers install-pc', false);
        $lib->patchPkgconfPrefix(['sqlite3.pc']);
    }
}
