# Shipping

A Ripht server ships as one executable with PHP linked in, next to your app's files.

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
- the app directory: `public/`, your source, and `vendor/` after `composer install --no-dev`

Run the executable from the directory that holds the app, since `App::discover("hello")` resolves against the working directory. The app's source isn't inside the executable; ship them together.

Release builds of Ripht target macOS and Linux with glibc, each on arm64 and x86_64, and Windows x86_64. Build each executable on the system and architecture it runs on, in CI or a container: a Mac build runs only on macOS, and an arm64 build only on arm64.

## Security updates

A PHP security release reaches you as a Ripht release with new PHP builds. Install that release (from [Releases](https://github.com/riphtstack/ripht/releases), or with the installer from [Install](../README.md#install) using `https://github.com/riphtstack/ripht/releases/download/$tag/install.sh`). Then, in your project, select the patched version by its full number (`ripht use 8.5.14`, say: a branch name keeps the build you already have), run `ripht use` with no argument to check the version it prints, rebuild, and redeploy the executable.

Some Ripht releases can't use the PHP builds an older Ripht made. `ripht builds` marks those builds, and selecting one fails with the `ripht use` command that replaces it (add `--global` for your default build). `ripht setup`, `ripht use` and `ripht add` replace an older build with the same name on their own, and move the default along with it.

## PHP with your own extensions

Ripht drives [static-php-cli](https://github.com/crazywhalecc/static-php-cli) to compile PHP with the extensions you choose:

1. Check out static-php-cli at the commit your Ripht release pins (set `tag` to that release tag from [Releases](https://github.com/riphtstack/ripht/releases), `v` included). A CLI built from `main` uses [main's pin](https://github.com/riphtstack/ripht/blob/main/crates/ripht-build/src/spc-sha) instead.

   ```sh
   tag='v<release>'
   git clone https://github.com/crazywhalecc/static-php-cli && git -C static-php-cli checkout "$(curl -fsSL https://raw.githubusercontent.com/riphtstack/ripht/$tag/crates/ripht-build/src/spc-sha)" && composer --working-dir=static-php-cli install --no-dev
   ```
2. Build from static-php-cli's `craft.yml` and select the result:

   ```sh
   ripht build craft.yml --spc /path/to/static-php-cli --use
   cargo build --release
   ```

Ripht adds the `cli` and `embed` SAPIs it needs and builds against the new PHP. `ripht spc …` passes its arguments to an installed static-php-cli 3.x.

## App bundles

To move the app as one file, `ripht app pack --output hello.bundle hello` writes the app directory, not the executable, as one deterministic archive, and `ripht app unpack --cache DIR hello.bundle` extracts it on the server. Ship the executable beside it.
