# Shipping

A Ripht server ships as one executable with PHP linked in. Your app's files go next to it or, on macOS and Linux, [inside it](#one-file-with-the-app-inside).

## Choose the PHP

Pick the PHP branch your server will carry. `ripht use` picks the PHP build Cargo links against, by branch:

```sh
ripht use 8.4
```

It downloads that build from the release, checks it against `SHA256SUMS`, and writes `ripht.toml` (`[php] build = "8.4.29"`) and `.cargo/config.toml` in your project, so `cargo build` links that PHP. `ripht builds` lists what's installed. To link a PHP build you made yourself, set `RIPHT_PHP_SAPI_PREFIX` to its install prefix; it wins over `ripht use`.

The release's PHP builds carry the extensions most apps use: `bcmath`, `curl`, `gd`, `intl`, `mbstring`, `pdo_mysql`, `pdo_pgsql`, `pdo_sqlite`, `redis`, `sodium`, `zip` (not in the Windows PHP 8.6 build) and more; `ripht ext list` prints them all. Ripht requires non-thread-safe PHP at or above its branch's security floor: 8.4.29, 8.5.14 or 8.6.1.

## Build and stage

A release build of the server, staged next to the app, is the whole deploy:

```sh
cargo build --release
mkdir deploy && cp target/release/hello-host deploy/ && cp -R hello deploy/
```

`deploy/` is what goes to the server:

- the executable (87 MB for the `hello` server with PHP 8.4.29 on Apple Silicon, linked only against system libraries)
- the app directory: `public/`, your source, and `vendor/` after `ripht composer install --no-dev`

Run the executable from the directory that holds the app, since `App::discover("hello")` resolves against the working directory.

Release builds of Ripht target macOS and Linux with glibc, each on arm64 and x86_64, and Windows x86_64. Build each executable on the system and architecture it runs on, in CI or a container: a Mac build runs only on macOS, and an arm64 build only on arm64.

## Security updates

A PHP security release reaches you as a Ripht release with new PHP builds. Install that release (from [Releases](https://github.com/riphtstack/ripht/releases), or with the installer from [Install](../README.md#install) using `https://github.com/riphtstack/ripht/releases/download/$tag/install.sh`). Then, in your project, select the patched version by its full number (`ripht use 8.5.14`, say: a branch name keeps the build you already have), run `ripht use` with no argument to check the version it prints, rebuild, redeploy the executable, and restart the server.

After you update Ripht, replace every PHP build an older Ripht made. `ripht builds` marks those builds, and selecting one fails with the `ripht use` command that replaces it (add `--global` for your default build). A build made by a newer Ripht needs a Ripht update. `ripht setup`, `ripht use` and `ripht add` replace an older build with the same name on their own, and move the default along with it.

A Composer security release reaches you the same way, because `composer self-update` is off in Ripht. A program that [has Composer inside](php-command.md#composer-in-your-own-program) gets it when you update the `ripht` crate and rebuild.

## A read-only Ripht home

`ripht setup` writes everything that `ripht serve` and `ripht composer` need into the Ripht home (`~/.ripht`, or `$RIPHT_HOME`), so the home can be read-only afterwards, in a container image for example. If the app uses another PHP build than the one `ripht setup` installed, run `ripht composer --version` on that build once before you make the home read-only.

`ripht composer` also needs `HOME` or `COMPOSER_HOME` for its settings and its cache. Where `HOME` isn't set, set `COMPOSER_HOME` to a writable directory. If `HOME` can't be written, Composer works without a cache, and `COMPOSER_HOME` gives it one.

## PHP with your own extensions

Ripht drives [static-php-cli](https://github.com/crazywhalecc/static-php-cli) to compile PHP with the extensions you choose:

1. Check out static-php-cli at the commit your Ripht release pins (set `tag` to that release tag from [Releases](https://github.com/riphtstack/ripht/releases), `v` included). A CLI built from `main` uses [main's pin](https://github.com/riphtstack/ripht/blob/main/crates/ripht-build/src/spc-sha) instead.

   ```sh
   tag='v<release>'
   git clone https://github.com/crazywhalecc/static-php-cli && git -C static-php-cli checkout "$(curl -fsSL https://raw.githubusercontent.com/riphtstack/ripht/$tag/crates/ripht-build/src/spc-sha)" && ripht composer --working-dir=static-php-cli install --no-dev
   ```
2. Build from static-php-cli's `craft.yml` and select the result:

   ```sh
   ripht build craft.yml --spc /path/to/static-php-cli --use
   cargo build --release
   ```

Ripht adds the `cli` and `embed` SAPIs it needs and builds against the new PHP. Keep `phar`, `filter` and `mbstring` or `iconv` among the extensions: Composer needs them, both for `ripht composer` and for the check that `ripht serve` makes. `ripht spc …` passes its arguments to an installed static-php-cli 3.x.

## One file with the app inside

On macOS and Linux, the executable can carry the app directory. `build.rs` packs it, using Ripht's `build` feature, which links no PHP:

```sh
cargo add --build ripht --no-default-features --features build
```

```rust,no_run
// build.rs
fn main() -> Result<(), Box<dyn std::error::Error>> {
    ripht::build::embed_app("hello")?;
    Ok(())
}
```

`main.rs` opens it with `App::embedded` in place of `App::discover` (requires the `embed` feature, which `serve` enables):

```rust,no_run
// src/main.rs
use ripht::App;

fn main() -> ripht::Result<()> {
    App::embedded(ripht::include_app!().cache_dir("/var/lib/hello"))?
        .serve("127.0.0.1:8747")
        .workers(4)
        .run()
}
```

The first start unpacks the app into a directory of its own under `cache_dir`, and PHP runs from the files there. On a server, set `cache_dir` to a directory that belongs to the server's user. Without it, Ripht unpacks into that user's cache directory, or into the system's temporary directory when it can't write there, and macOS and Linux clean out old temporary files. Each release unpacks into a new directory; delete the old one once the old server has stopped. Have the app write its logs and uploads somewhere else, since a new release starts from a fresh copy of its files.

Keep the app in a directory of its own, as `hello` is here. In the directory that holds `Cargo.toml`, `target/` is part of the app, and Cargo would run `build.rs` on every build.

`.git` and `vendor/bin` stay out of the executable. The build stops at `.env`, `.env.*` (`.env.example` and `.env.dist` are fine) and Composer's `auth.json`, since anyone who has the executable can read them. It stops at symlinks such as `public/storage` too. To leave a path out, or to embed a `.env` anyway, use the builder in `build.rs`:

```rust,no_run
use ripht::build::AppEmbedder;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    AppEmbedder::new("hello")
        .exclude("public/storage")
        .include(".env")
        .write()?;
    Ok(())
}
```

The [`tally` example](https://github.com/riphtstack/ripht/tree/main/crates/ripht/examples/tally) is a complete program built this way: one executable that serves its app and runs PHP scripts.

## App bundles

To move the app as one file, `ripht app pack --output hello.bundle hello` writes the app directory, not the executable, as one deterministic archive, and `ripht app unpack --cache DIR hello.bundle` extracts it on the server. Ship the executable beside it. `.git` stays out. Files that usually contain secrets are packed, and a warning names them: `.env`, `.env.*` (`.env.example` and `.env.dist` are fine) and Composer's `auth.json`.
