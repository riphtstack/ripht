# ripht-composer

[![Crates.io](https://img.shields.io/crates/v/ripht-composer)](https://crates.io/crates/ripht-composer)
[![docs.rs](https://docs.rs/ripht-composer/badge.svg)](https://docs.rs/ripht-composer)
![Status: Beta](https://img.shields.io/badge/status-beta-orange)

**The [Composer](https://getcomposer.org) that Ripht carries: one `composer.phar`, compiled into your program and written to a directory you name.**

This crate holds the file and nothing that runs it. Start it with PHP 7.2.5 or newer, or use [`ripht`](https://crates.io/crates/ripht) with its `composer` feature, which runs it on the PHP inside your program.

```sh
cargo add ripht-composer
```

```rust,no_run
use std::path::Path;
use std::process::Command;

fn main() -> std::io::Result<()> {
    let phar = ripht_composer::ensure_phar(Path::new("/var/lib/cedar/composer"))?;

    println!("Composer {}", ripht_composer::VERSION);
    Command::new("php").arg(phar).arg("install").status()?;
    Ok(())
}
```

- `ensure_phar` compares the file with the bytes in your program each time, and writes it when it is missing or differs.
- Several processes can share the directory, and a read-only directory works once it holds the file.
- Pass a directory that only its owner can write. Anyone else who can write there can change the file before PHP reads it.

## Where the file comes from

`composer.phar` is Composer's own release, unchanged. Its SHA-256 matches the one Composer publishes, and its signature matches Composer's public key, `releases.pub`.

## License

This crate's own code is MIT licensed (see [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE)). `composer.phar` holds Composer, the PHP packages it uses and Mozilla's root certificates, under the MIT, BSD-3-Clause and MPL-2.0 licenses. [`LICENSES.txt`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-composer/LICENSES.txt) has every text: ship it with a program that contains this crate.
