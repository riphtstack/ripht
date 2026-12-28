#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use ripht_build::{
    BuildSapi, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock, RuntimeRecipe,
    static_php_cli,
};
use ripht_runtime_manifest::{
    BuiltExtension, BuiltExtensions, ExtensionInputs, LINK_PLAN_SCHEMA_VERSION, ProviderPin,
    REQUIRED_PHP_HEADERS, RuntimeTargetTriple, inspect_link_plan_from_bytes,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The extensions PHP reports from `get_loaded_extensions()` beyond a
/// provider's static closure on every version, spelled as PHP reports them.
const CORE_EXTENSIONS: [&str; 9] = [
    "Core",
    "date",
    "hash",
    "json",
    "pcre",
    "random",
    "Reflection",
    "SPL",
    "standard",
];

/// The names PHP 8.5 reports in addition: OPcache is built into every 8.5 PHP.
const PHP_8_5_EXTENSIONS: [&str; 3] = ["lexbor", "uri", "Zend OPcache"];

/// A stand-in `bin/php` that prints one probe result for `version` listing
/// exactly `loaded`.
fn probe_script_for(version: &str, loaded: &[&str]) -> String {
    let names = loaded
        .iter()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(",");

    format!(
        "#!/bin/sh\nprintf '%s' '{{\"php_version\":\"{version}\",\"sapi\":\"cli\",\"zts\":false,\"extensions\":[{names}]}}'\n"
    )
}

/// A stand-in `bin/php` for PHP 8.5.14 that lists `extensions` plus the core set.
fn probe_script(extensions: &[&str]) -> String {
    let loaded = extensions
        .iter()
        .chain(CORE_EXTENSIONS.iter())
        .chain(PHP_8_5_EXTENSIONS.iter())
        .copied()
        .collect::<Vec<_>>();

    probe_script_for("8.5.14", &loaded)
}

fn recipe(target: &str) -> RuntimeRecipe {
    recipe_for("8.5.14", target)
}

fn recipe_for(version: &str, target: &str) -> RuntimeRecipe {
    RuntimeRecipe::builder(
        version,
        RuntimeTargetTriple::new(target).unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Cli)
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap()
}

fn build_lock(recipe: &RuntimeRecipe) -> RuntimeBuildLock {
    let closure = BuiltExtensions::new(recipe.extensions().iter().map(|extension| {
        BuiltExtension::builtin(
            extension.name().clone(),
            extension.sources().iter().copied(),
            Some(recipe.php_version().to_string()),
        )
        .unwrap()
    }))
    .unwrap();

    RuntimeBuildLock::new(
        recipe,
        ProviderPin::new(
            "static-php-cli",
            "3.0.0-alpha1+ripht.1",
            recipe.target().clone(),
            DIGEST,
        )
        .unwrap(),
        closure,
        vec![
            ResolvedArtifact::new(
                "php-src",
                ResolvedArtifactKind::Source,
                format!(
                    "https://www.php.net/distributions/php-{}.tar.xz",
                    recipe.php_version()
                ),
                DIGEST,
            )
            .unwrap(),
        ],
    )
    .unwrap()
}

struct Fixture {
    root: TempDir,
    workspace: PathBuf,
}

impl Fixture {
    fn new(libs: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let buildroot = workspace.join("buildroot");
        for directory in [
            buildroot.join("bin"),
            buildroot.join("include/php/main"),
            buildroot.join("include/php/Zend"),
            buildroot.join("lib/pkgconfig"),
            workspace.join("source/php-src/main"),
        ] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::write(buildroot.join("bin/php"), probe_script(&[])).unwrap();
        fs::set_permissions(buildroot.join("bin/php"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            buildroot.join("bin/php-config"),
            format!(
                "#!/bin/sh\nprefix=\"{}\"\nexec_prefix=\"${{prefix}}\"\nlibs=\"{libs}\"\nconfigure_options=\"\"\ncase \"$1\" in\n  --configure-options) echo \"$configure_options\" ;;\n  --libs) echo \"$libs\" ;;\nesac\n",
                buildroot.display()
            ),
        )
        .unwrap();
        fs::set_permissions(
            buildroot.join("bin/php-config"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(
            buildroot.join("include/php/main/php_config.h"),
            "#define HAVE_JIT 1\n",
        )
        .unwrap();
        fs::write(
            buildroot.join("include/php/main/php_version.h"),
            "#define PHP_VERSION \"8.5.14\"\n",
        )
        .unwrap();
        for header in REQUIRED_PHP_HEADERS {
            fs::write(buildroot.join("include/php").join(header), b"header").unwrap();
        }
        write_archive(&buildroot.join("lib/libphp.a"), &["zend_jit.o"]);
        write_archive(&buildroot.join("lib/libz.a"), &["z.o"]);
        fs::write(
            buildroot.join("lib/pkgconfig/php.pc"),
            b"prefix=${pcfiledir}/../..\n",
        )
        .unwrap();
        fs::write(workspace.join("source/php-src/main/main.c"), b"patched").unwrap();
        Self { root, workspace }
    }

    fn destination(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }
}

fn write_archive(path: &Path, members: &[&str]) {
    let members = members
        .iter()
        .map(|member| (*member, b"x".to_vec()))
        .collect::<Vec<_>>();
    write_archive_members(path, &members);
}

/// Writes a GNU archive; a name past 15 bytes goes in the `//` name table.
fn write_archive_members(path: &Path, members: &[(&str, Vec<u8>)]) {
    let mut names = Vec::new();
    let mut headers = Vec::new();
    for (member, _) in members {
        if member.len() > 15 {
            headers.push(format!("/{}", names.len()));
            names.extend_from_slice(format!("{member}/\n").as_bytes());
        } else {
            headers.push(format!("{member}/"));
        }
    }
    let mut archive = fs::File::create(path).unwrap();
    archive.write_all(b"!<arch>\n").unwrap();
    if !names.is_empty() {
        write_member(&mut archive, "//", &names);
    }
    for (header, (_, body)) in headers.iter().zip(members) {
        write_member(&mut archive, header, body);
    }
}

/// An x86-64 ELF relocatable object defining `symbol` as a global function.
fn elf_object(symbol: &str) -> Vec<u8> {
    use object::write::{Object, StandardSection, Symbol, SymbolSection};
    use object::{Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope};

    let mut object = Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
    let text = object.section_id(StandardSection::Text);
    let offset = object.append_section_data(text, &[0xc3], 1);
    object.add_symbol(Symbol {
        name: symbol.as_bytes().to_vec(),
        value: offset,
        size: 1,
        kind: SymbolKind::Text,
        scope: SymbolScope::Linkage,
        weak: false,
        section: SymbolSection::Section(text),
        flags: SymbolFlags::None,
    });
    object.write().unwrap()
}

fn write_member(archive: &mut fs::File, name: &str, body: &[u8]) {
    let header = format!(
        "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        name,
        "0",
        "0",
        "0",
        "100644",
        body.len()
    );
    assert_eq!(header.len(), 60);
    archive.write_all(header.as_bytes()).unwrap();
    archive.write_all(body).unwrap();
    if body.len() % 2 == 1 {
        archive.write_all(b"\n").unwrap();
    }
}

fn file_digest(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

fn plan(prefix: &Path, target: &str) -> Value {
    let target = RuntimeTargetTriple::new(target).unwrap();
    let bytes = fs::read(prefix.join("lib/ripht-link-plan.json")).unwrap();
    inspect_link_plan_from_bytes(
        target.os().unwrap(),
        target.arch(),
        target.environment().unwrap_or_default(),
        prefix,
        &bytes,
        "fixture",
    )
    .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn materializes_macos_prefix_with_relocatable_config_and_source_identity() {
    let fixture = Fixture::new(
        "-Lplaceholder -lphp -lz -pthread -pthread -Wl,-dead_strip -Wl,-dead_strip -lz -lstdc++ -framework CoreFoundation",
    );
    let buildroot = fixture.workspace.join("buildroot");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();
    fs::write(
        buildroot.join("bin/php-config"),
        config.replace("-Lplaceholder", &format!("-L{}/lib", buildroot.display())),
    )
    .unwrap();
    let compiler_rt = fixture.root.path().join("libclang_rt.osx.a");
    write_archive(&compiler_rt, &["builtins.o"]);
    let compiler_rt_sha256 = file_digest(&compiler_rt);
    let recipe = recipe("aarch64-apple-darwin");
    let lock = build_lock(&recipe);
    let destination = fixture.destination("prefix");

    let result = static_php_cli::materialize_prefix(
        &recipe,
        &lock,
        &fixture.workspace,
        &destination,
        &static_php_cli::PlatformInputs::MacOs {
            compiler_sha256: DIGEST.to_string(),
            sdk_sha256: DIGEST.to_string(),
            compiler_rt,
            compiler_rt_sha256,
        },
    )
    .unwrap();

    assert_eq!(result.path(), destination);
    assert_eq!(result.php_sha256().len(), 64);
    assert_eq!(result.link_plan_sha256().len(), 64);
    let generated = plan(&destination, "aarch64-apple-darwin");
    let directives = generated["directives"].as_array().unwrap();
    assert_eq!(
        directives
            .iter()
            .filter(|value| value.as_str() == Some("rustc-link-lib=dylib=z"))
            .count(),
        2
    );
    assert_eq!(
        directives
            .iter()
            .filter(|value| value.as_str() == Some("rustc-link-arg=-pthread"))
            .count(),
        2
    );
    assert_eq!(
        directives
            .iter()
            .filter(|value| value.as_str() == Some("rustc-link-arg=-Wl,-dead_strip"))
            .count(),
        2
    );
    let installed_config = fs::read_to_string(destination.join("bin/php-config")).unwrap();
    assert!(installed_config.contains("prefix=\"$(CDPATH="));
    assert!(installed_config.contains("${prefix}/lib"));
    assert!(!installed_config.contains(fixture.workspace.to_str().unwrap()));
    let plan = plan(&destination, "aarch64-apple-darwin");
    assert_eq!(plan["schema_version"], LINK_PLAN_SCHEMA_VERSION);
    assert_eq!(
        plan["source_inputs"].as_object().unwrap().len(),
        6,
        "{plan:#}"
    );
    assert_eq!(
        plan["source_inputs"]["build_lock_sha256"],
        lock.sha256().unwrap()
    );
    assert_eq!(
        plan["source_inputs"]["staticphp_builder_sha256"],
        lock.provider().executable_sha256()
    );
}

#[test]
fn materializes_linux_prefix_with_one_dependency_archive_and_deduplication() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz -lstdc++ -lz -lfoo -pthread");
    let buildroot = fixture.workspace.join("buildroot");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();
    fs::write(
        buildroot.join("bin/php-config"),
        config.replace("-Lplaceholder", &format!("-L{}/lib", buildroot.display())),
    )
    .unwrap();
    write_archive_members(
        &buildroot.join("lib/libfoo.a"),
        &[
            (
                "a_member_name_past_sixteen_bytes.o",
                elf_object("ripht_probe"),
            ),
            ("z.o", b"x".to_vec()),
        ],
    );
    let recipe = recipe("x86_64-unknown-linux-musl");
    let destination = fixture.destination("prefix");

    static_php_cli::materialize_prefix(
        &recipe,
        &build_lock(&recipe),
        &fixture.workspace,
        &destination,
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: DIGEST.to_string(),
        },
    )
    .unwrap();

    let plan = plan(&destination, "x86_64-unknown-linux-musl");
    assert_eq!(
        plan["directives"],
        serde_json::json!([
            "rustc-link-search=native={prefix}/lib",
            "rustc-link-arg=-Wl,--whole-archive",
            "rustc-link-arg={prefix}/lib/libphp.a",
            "rustc-link-arg=-Wl,--no-whole-archive",
            "rustc-link-arg={prefix}/lib/libripht_php_deps.a",
            "rustc-link-arg=-lstdc++",
            "rustc-link-arg=-pthread",
            "rustc-link-lib=dylib=c",
            "rustc-link-lib=dylib=resolv",
        ])
    );
    let archives = plan["archives"]
        .as_array()
        .unwrap()
        .iter()
        .map(|archive| archive["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        archives,
        [
            "lib/libfoo.a",
            "lib/libphp.a",
            "lib/libripht_php_deps.a",
            "lib/libz.a"
        ]
    );

    let merged = fs::read(destination.join("lib/libripht_php_deps.a")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&merged)),
        "54ca2da3b72ce598c483e033155c5af2937e56ea8f604898d68756b7f40771bd"
    );
    let merged = object::read::archive::ArchiveFile::parse(&*merged).unwrap();
    let members = merged
        .members()
        .map(|member| String::from_utf8(member.unwrap().name().to_vec()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        members,
        ["z.o", "a_member_name_past_sixteen_bytes.o", "z.o"]
    );
    let symbols = merged
        .symbols()
        .unwrap()
        .expect("a symbol index")
        .map(|symbol| String::from_utf8(symbol.unwrap().name().to_vec()).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(symbols, ["ripht_probe"]);
}

#[test]
fn rejects_a_thin_dependency_archive() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lthin");
    let buildroot = fixture.workspace.join("buildroot");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();
    fs::write(
        buildroot.join("bin/php-config"),
        config.replace("-Lplaceholder", &format!("-L{}/lib", buildroot.display())),
    )
    .unwrap();
    let mut thin = fs::File::create(buildroot.join("lib/libthin.a")).unwrap();
    thin.write_all(b"!<thin>\n").unwrap();
    write_member(&mut thin, "z.o/", b"");
    drop(thin);
    let recipe = recipe("x86_64-unknown-linux-musl");
    let destination = fixture.destination("prefix");

    assert!(matches!(
        static_php_cli::materialize_prefix(
            &recipe,
            &build_lock(&recipe),
            &fixture.workspace,
            &destination,
            &static_php_cli::PlatformInputs::Linux {
                compiler_sha256: DIGEST.to_string(),
            },
        ),
        Err(static_php_cli::PrefixError::InvalidArchive { .. })
    ));
    assert!(!destination.exists());
}

#[test]
fn linux_link_plan_includes_the_cxx_runtime_for_a_c_only_build() {
    let fixture = Fixture::new("-lphp -lz");
    let recipe = recipe("x86_64-unknown-linux-gnu");
    let destination = fixture.destination("prefix");
    static_php_cli::materialize_prefix(
        &recipe,
        &build_lock(&recipe),
        &fixture.workspace,
        &destination,
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: DIGEST.to_string(),
        },
    )
    .unwrap();

    let plan = plan(&destination, "x86_64-unknown-linux-gnu");
    let directives = plan["directives"].as_array().unwrap();
    assert_eq!(
        directives
            .iter()
            .filter(|directive| *directive == "rustc-link-arg=-lstdc++")
            .count(),
        1
    );
}

#[test]
fn validates_php_config_without_executing_the_script() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz -lstdc++");
    let buildroot = fixture.workspace.join("buildroot");
    let marker = fixture.root.path().join("php-config-executed");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();
    fs::write(
        buildroot.join("bin/php-config"),
        config
            .replace(
                "#!/bin/sh",
                &format!("#!/bin/sh\ntouch '{}'", marker.display()),
            )
            .replace("-Lplaceholder", &format!("-L{}/lib", buildroot.display())),
    )
    .unwrap();
    let runtime_recipe = recipe("x86_64-unknown-linux-musl");

    static_php_cli::materialize_prefix(
        &runtime_recipe,
        &build_lock(&runtime_recipe),
        &fixture.workspace,
        &fixture.destination("prefix"),
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: DIGEST.to_string(),
        },
    )
    .unwrap();

    assert!(!marker.exists());
}

#[test]
fn rejects_empty_linux_compiler_identity() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz");
    let runtime_recipe = recipe("x86_64-unknown-linux-musl");

    let result = static_php_cli::materialize_prefix(
        &runtime_recipe,
        &build_lock(&runtime_recipe),
        &fixture.workspace,
        &fixture.destination("prefix"),
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: String::new(),
        },
    );

    assert!(matches!(
        result,
        Err(static_php_cli::PrefixError::MissingPlatformIdentity)
    ));
}

#[test]
fn rejects_replaced_compiler_rt_before_copy() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz");
    let compiler_rt = fixture.root.path().join("libclang_rt.osx.a");
    write_archive(&compiler_rt, &["builtins.o"]);
    let compiler_rt_sha256 = file_digest(&compiler_rt);
    fs::write(&compiler_rt, b"foreign").unwrap();
    let runtime_recipe = recipe("aarch64-apple-darwin");

    let result = static_php_cli::materialize_prefix(
        &runtime_recipe,
        &build_lock(&runtime_recipe),
        &fixture.workspace,
        &fixture.destination("prefix"),
        &static_php_cli::PlatformInputs::MacOs {
            compiler_sha256: DIGEST.to_string(),
            sdk_sha256: DIGEST.to_string(),
            compiler_rt,
            compiler_rt_sha256,
        },
    );

    assert!(matches!(
        result,
        Err(static_php_cli::PrefixError::PlatformInputMismatch { .. })
    ));
}

#[test]
fn proves_runtime_extensions_and_compiled_configuration() {
    materialize_configured(
        "'--with-config-file-path=/etc/ripht/php' '--with-config-file-scan-dir=/etc/ripht/php/conf.d'",
    )
    .unwrap();
}

#[test]
fn a_longer_configuration_path_is_not_the_requested_one() {
    let error = materialize_configured(
        "--with-config-file-path=/etc/ripht/php8 --with-config-file-scan-dir=/etc/ripht/php/conf.d",
    )
    .unwrap_err();

    assert!(
        error.to_string().ends_with(
            "expected --with-config-file-path=/etc/ripht/php, \
             found --with-config-file-path=/etc/ripht/php8"
        ),
        "{error}"
    );
}

/// Materializes a prefix for a recipe that reads its settings from
/// `/etc/ripht/php`, from a PHP configured with `configure_options`.
fn materialize_configured(
    configure_options: &str,
) -> Result<static_php_cli::Prefix, static_php_cli::PrefixError> {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz");
    let buildroot = fixture.workspace.join("buildroot");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();
    fs::write(
        buildroot.join("bin/php-config"),
        config
            .replace("-Lplaceholder", &format!("-L{}/lib", buildroot.display()))
            .replace(
                "configure_options=\"\"",
                &format!("configure_options=\"{configure_options}\""),
            ),
    )
    .unwrap();
    fs::write(buildroot.join("bin/php"), probe_script(&["curl"])).unwrap();
    fs::set_permissions(buildroot.join("bin/php"), fs::Permissions::from_mode(0o755)).unwrap();
    let recipe = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        ExtensionInputs {
            baseline: vec!["curl".to_string()],
            ..ExtensionInputs::new()
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Cli)
    .sapi(BuildSapi::Embed)
    .configuration_file_path("/etc/ripht/php")
    .unwrap()
    .configuration_scan_directory("/etc/ripht/php/conf.d")
    .unwrap()
    .build()
    .unwrap();
    let compiler_rt = fixture.root.path().join("libclang_rt.osx.a");
    write_archive(&compiler_rt, &["builtins.o"]);
    let compiler_rt_sha256 = file_digest(&compiler_rt);

    static_php_cli::materialize_prefix(
        &recipe,
        &build_lock(&recipe),
        &fixture.workspace,
        &fixture.destination("prefix"),
        &static_php_cli::PlatformInputs::MacOs {
            compiler_sha256: DIGEST.to_string(),
            sdk_sha256: DIGEST.to_string(),
            compiler_rt,
            compiler_rt_sha256,
        },
    )
}

/// Materializes a Linux prefix for a PHP `version` whose `bin/php` reports
/// exactly `loaded`.
fn materialize_with_probe(
    version: &str,
    loaded: &[&str],
) -> Result<static_php_cli::Prefix, static_php_cli::PrefixError> {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz -lstdc++ -lz -pthread");
    let buildroot = fixture.workspace.join("buildroot");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();

    fs::write(
        buildroot.join("bin/php-config"),
        config.replace("-Lplaceholder", &format!("-L{}/lib", buildroot.display())),
    )
    .unwrap();
    fs::write(
        buildroot.join("include/php/main/php_version.h"),
        format!("#define PHP_VERSION \"{version}\"\n"),
    )
    .unwrap();
    fs::write(buildroot.join("bin/php"), probe_script_for(version, loaded)).unwrap();
    fs::set_permissions(buildroot.join("bin/php"), fs::Permissions::from_mode(0o755)).unwrap();

    let recipe = recipe_for(version, "x86_64-unknown-linux-musl");

    static_php_cli::materialize_prefix(
        &recipe,
        &build_lock(&recipe),
        &fixture.workspace,
        &fixture.destination("prefix"),
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: DIGEST.to_string(),
        },
    )
}

fn materialize_mbregex_with_probe(
    probe: &str,
) -> Result<static_php_cli::Prefix, static_php_cli::PrefixError> {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz -lstdc++ -lz -pthread");
    let buildroot = fixture.workspace.join("buildroot");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();
    fs::write(
        buildroot.join("bin/php-config"),
        config.replace("-Lplaceholder", &format!("-L{}/lib", buildroot.display())),
    )
    .unwrap();
    fs::write(
        buildroot.join("bin/php"),
        format!("#!/bin/sh\nprintf '%s' '{probe}'\n"),
    )
    .unwrap();
    fs::set_permissions(buildroot.join("bin/php"), fs::Permissions::from_mode(0o755)).unwrap();
    let recipe = RuntimeRecipe::builder(
        "8.5.14",
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        ExtensionInputs {
            baseline: vec!["mbregex".into(), "mbstring".into()],
            composer_required: vec![],
            explicit_additions: vec![],
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Cli)
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap();

    static_php_cli::materialize_prefix(
        &recipe,
        &build_lock(&recipe),
        &fixture.workspace,
        &fixture.destination("prefix"),
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: DIGEST.to_string(),
        },
    )
}

#[test]
fn a_build_option_extension_is_proven_by_its_function_not_a_module() {
    let names = CORE_EXTENSIONS
        .iter()
        .chain(PHP_8_5_EXTENSIONS.iter())
        .chain(["mbstring"].iter())
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(",");
    let probe = |mb_ereg: bool| {
        format!(
            r#"{{"php_version":"8.5.14","sapi":"cli","zts":false,"extensions":[{names}],"functions":{{"mb_ereg":{mb_ereg}}}}}"#
        )
    };

    materialize_mbregex_with_probe(&probe(true)).unwrap();
    assert!(matches!(
        materialize_mbregex_with_probe(&probe(false)),
        Err(static_php_cli::PrefixError::MissingRuntimeExtension { extension }) if extension == "mbregex"
    ));
}

#[test]
fn the_probe_expects_lexbor_uri_and_opcache_from_php_8_5_and_not_before() {
    let core = CORE_EXTENSIONS.to_vec();
    let with_8_5 = core
        .iter()
        .chain(PHP_8_5_EXTENSIONS.iter())
        .copied()
        .collect::<Vec<_>>();

    materialize_with_probe("8.4.29", &core).unwrap();
    materialize_with_probe("8.5.14", &with_8_5).unwrap();

    assert!(matches!(
        materialize_with_probe("8.4.29", &with_8_5),
        Err(static_php_cli::PrefixError::UnexpectedRuntimeExtension { extension })
            if extension == "lexbor"
    ));
    assert!(matches!(
        materialize_with_probe("8.5.14", &core),
        Err(static_php_cli::PrefixError::MissingRuntimeExtension { extension })
            if extension == "lexbor"
    ));
}

#[test]
fn rejects_existing_destination_unsupported_tokens_and_escaping_archive_links() {
    let fixture = Fixture::new("-Lplaceholder -lphp -Xlinker");
    let buildroot = fixture.workspace.join("buildroot");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();
    fs::write(
        buildroot.join("bin/php-config"),
        config.replace("-Lplaceholder", &format!("-L{}/lib", buildroot.display())),
    )
    .unwrap();
    let recipe = recipe("x86_64-unknown-linux-musl");
    let destination = fixture.destination("prefix");
    assert!(matches!(
        static_php_cli::materialize_prefix(
            &recipe,
            &build_lock(&recipe),
            &fixture.workspace,
            &destination,
            &static_php_cli::PlatformInputs::Linux {
                compiler_sha256: DIGEST.to_string(),
            },
        ),
        Err(static_php_cli::PrefixError::UnsupportedPhpConfigToken { .. })
    ));
    assert!(!destination.exists());

    fs::create_dir(&destination).unwrap();
    assert!(matches!(
        static_php_cli::materialize_prefix(
            &recipe,
            &build_lock(&recipe),
            &fixture.workspace,
            &destination,
            &static_php_cli::PlatformInputs::Linux {
                compiler_sha256: DIGEST.to_string(),
            },
        ),
        Err(static_php_cli::PrefixError::DestinationExists { .. })
    ));

    fs::remove_dir(&destination).unwrap();
    let outside = fixture.root.path().join("outside.a");
    write_archive(&outside, &["outside.o"]);
    symlink(&outside, buildroot.join("lib/libescape.a")).unwrap();
    let result = static_php_cli::materialize_prefix(
        &recipe,
        &build_lock(&recipe),
        &fixture.workspace,
        &destination,
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: DIGEST.to_string(),
        },
    );
    assert!(
        matches!(result, Err(static_php_cli::PrefixError::UnsafeInput { .. })),
        "{result:?}"
    );
}

#[test]
fn sqlite_archive_includes_the_provider_headers() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lsqlite3");
    let buildroot = fixture.workspace.join("buildroot");
    write_archive(&buildroot.join("lib/libsqlite3.a"), &["sqlite3.o"]);
    let recipe = recipe("x86_64-unknown-linux-musl");
    let destination = fixture.destination("prefix");
    let missing_header = static_php_cli::materialize_prefix(
        &recipe,
        &build_lock(&recipe),
        &fixture.workspace,
        &destination,
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: DIGEST.to_string(),
        },
    );
    assert!(matches!(
        missing_header,
        Err(static_php_cli::PrefixError::Io { path, source })
            if path == buildroot.join("include/sqlite3.h") && source.kind() == std::io::ErrorKind::NotFound
    ));
    assert!(!destination.exists());

    fs::write(buildroot.join("include/sqlite3.h"), b"api").unwrap();
    fs::write(buildroot.join("include/sqlite3ext.h"), b"extension").unwrap();

    let prefix = materialized_linux_prefix(&fixture, "prefix");
    assert_eq!(
        fs::read(prefix.path().join("include/sqlite3.h")).unwrap(),
        b"api"
    );
    assert_eq!(
        fs::read(prefix.path().join("include/sqlite3ext.h")).unwrap(),
        b"extension"
    );
}

#[test]
fn materializes_safe_selected_file_aliases_as_regular_files() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz");
    let buildroot = fixture.workspace.join("buildroot");
    let pkgconfig = buildroot.join("lib/pkgconfig");
    fs::write(pkgconfig.join("libpng16.pc"), b"Name: libpng16\n").unwrap();
    symlink("libpng16.pc", pkgconfig.join("libpng-current.pc")).unwrap();
    symlink("libpng-current.pc", pkgconfig.join("libpng.pc")).unwrap();

    write_archive(&buildroot.join("lib/libbrotlicommon.a"), &["brotli.o"]);
    symlink(
        "libbrotlicommon.a",
        buildroot.join("lib/libbrotli-current.a"),
    )
    .unwrap();
    symlink("libbrotli-current.a", buildroot.join("lib/libbrotli.a")).unwrap();

    let prefix = materialized_linux_prefix(&fixture, "prefix");
    let prefix = prefix.path();
    assert_eq!(
        fs::read(prefix.join("lib/pkgconfig/libpng.pc")).unwrap(),
        b"Name: libpng16\n"
    );
    assert!(
        !fs::symlink_metadata(prefix.join("lib/pkgconfig/libpng.pc"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read(prefix.join("lib/libbrotli.a")).unwrap(),
        fs::read(prefix.join("lib/libbrotlicommon.a")).unwrap()
    );
    assert!(
        !fs::symlink_metadata(prefix.join("lib/libbrotli.a"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn rejects_escaping_cyclic_and_directory_selected_aliases() {
    for alias in ["escape", "cycle", "directory"] {
        let fixture = Fixture::new("-Lplaceholder -lphp -lz");
        let pkgconfig = fixture.workspace.join("buildroot/lib/pkgconfig");
        match alias {
            "escape" => {
                fs::write(
                    fixture.workspace.join("buildroot/lib/outside.pc"),
                    b"outside",
                )
                .unwrap();
                symlink("../outside.pc", pkgconfig.join("alias.pc")).unwrap();
            }
            "cycle" => {
                symlink("second.pc", pkgconfig.join("alias.pc")).unwrap();
                symlink("alias.pc", pkgconfig.join("second.pc")).unwrap();
            }
            "directory" => {
                fs::create_dir(pkgconfig.join("records")).unwrap();
                symlink("records", pkgconfig.join("alias.pc")).unwrap();
            }
            _ => unreachable!(),
        }
        let runtime_recipe = recipe("x86_64-unknown-linux-musl");
        assert!(matches!(
            static_php_cli::materialize_prefix(
                &runtime_recipe,
                &build_lock(&runtime_recipe),
                &fixture.workspace,
                &fixture.destination("prefix"),
                &static_php_cli::PlatformInputs::Linux {
                    compiler_sha256: DIGEST.to_string(),
                },
            ),
            Err(static_php_cli::PrefixError::UnsafeInput { .. })
        ));
    }
}

#[test]
fn rejects_target_lock_and_symlinked_tree_mismatches() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz");
    let runtime_recipe = recipe("x86_64-unknown-linux-musl");
    let foreign = recipe("aarch64-apple-darwin");
    let destination = fixture.destination("prefix");
    assert!(matches!(
        static_php_cli::materialize_prefix(
            &runtime_recipe,
            &build_lock(&foreign),
            &fixture.workspace,
            &destination,
            &static_php_cli::PlatformInputs::Linux {
                compiler_sha256: DIGEST.to_string(),
            },
        ),
        Err(static_php_cli::PrefixError::BuildLockRecipe(_))
    ));

    let include = fixture.workspace.join("buildroot/include/php");
    let moved = fixture.workspace.join("include-real");
    fs::rename(&include, &moved).unwrap();
    symlink(&moved, &include).unwrap();
    assert!(matches!(
        static_php_cli::materialize_prefix(
            &runtime_recipe,
            &build_lock(&runtime_recipe),
            &fixture.workspace,
            &destination,
            &static_php_cli::PlatformInputs::Linux {
                compiler_sha256: DIGEST.to_string(),
            },
        ),
        Err(static_php_cli::PrefixError::UnsafeInput { .. })
    ));
}

#[test]
fn rejects_hard_linked_provider_outputs() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz");
    let php = fixture.workspace.join("buildroot/bin/php");
    let alias = fixture.root.path().join("php-alias");
    fs::hard_link(&php, alias).unwrap();
    let runtime_recipe = recipe("x86_64-unknown-linux-musl");

    assert!(matches!(
        static_php_cli::materialize_prefix(
            &runtime_recipe,
            &build_lock(&runtime_recipe),
            &fixture.workspace,
            &fixture.destination("prefix"),
            &static_php_cli::PlatformInputs::Linux {
                compiler_sha256: DIGEST.to_string(),
            },
        ),
        Err(static_php_cli::PrefixError::UnsafeInput { path }) if path == php
    ));
}

fn materialized_linux_prefix(fixture: &Fixture, name: &str) -> ripht_build::static_php_cli::Prefix {
    let buildroot = fixture.workspace.join("buildroot");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();
    fs::write(
        buildroot.join("bin/php-config"),
        config
            .replace("-Lplaceholder", &format!("-L{}/lib", buildroot.display()))
            .replace("-lphp -lz", "-lphp -lz -lstdc++"),
    )
    .unwrap();
    let recipe = recipe("x86_64-unknown-linux-musl");

    static_php_cli::materialize_prefix(
        &recipe,
        &build_lock(&recipe),
        &fixture.workspace,
        &fixture.destination(name),
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: DIGEST.to_string(),
        },
    )
    .unwrap()
}

#[test]
fn reopens_the_complete_selected_prefix_and_rejects_tree_changes() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz");
    let buildroot = fixture.workspace.join("buildroot");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();
    fs::write(
        buildroot.join("bin/php-config"),
        config
            .replace("-Lplaceholder", &format!("-L{}/lib", buildroot.display()))
            .replace("-lphp -lz", "-lphp -lz -lstdc++"),
    )
    .unwrap();
    let recipe = recipe("x86_64-unknown-linux-musl");
    let lock = build_lock(&recipe);
    let destination = fixture.destination("prefix");
    let prefix = static_php_cli::materialize_prefix(
        &recipe,
        &lock,
        &fixture.workspace,
        &destination,
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: DIGEST.to_string(),
        },
    )
    .unwrap();
    let identity = prefix.identity();
    let identity_json = serde_json::to_string(&identity).unwrap();
    let decoded = serde_json::from_str(&identity_json).unwrap();

    static_php_cli::Prefix::open(&recipe, &lock, &destination, &decoded).unwrap();
    fs::write(destination.join("unexpected"), b"replacement").unwrap();

    assert!(matches!(
        static_php_cli::Prefix::open(&recipe, &lock, &destination, &identity),
        Err(static_php_cli::PrefixError::IdentityMismatch { .. })
    ));
}

#[test]
fn reopening_rejects_a_symlinked_prefix_and_hard_linked_files() {
    let fixture = Fixture::new("-Lplaceholder -lphp -lz");
    let prefix = materialized_linux_prefix(&fixture, "prefix");
    let recipe = recipe("x86_64-unknown-linux-musl");
    let lock = build_lock(&recipe);
    let identity = prefix.identity();
    let link = fixture.destination("link");
    symlink(prefix.path(), &link).unwrap();

    assert!(matches!(
        static_php_cli::Prefix::open(&recipe, &lock, &link, &identity),
        Err(static_php_cli::PrefixError::UnverifiedTree(_))
    ));

    fs::hard_link(
        prefix.path().join("bin/php"),
        prefix.path().join("bin/php-alias"),
    )
    .unwrap();
    assert!(matches!(
        static_php_cli::Prefix::open(&recipe, &lock, prefix.path(), &identity),
        Err(static_php_cli::PrefixError::UnverifiedTree(_))
    ));
}

const RELATIVE_CHILD: &str = "RIPHT_BUILD_RELATIVE_PREFIX_CHILD";

/// A prefix named relative to the working directory, one level down, as a
/// workflow's `--out out/php` names it.
#[test]
fn materializes_a_prefix_named_relative_to_the_working_directory() {
    if std::env::var_os(RELATIVE_CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "materializes_a_prefix_named_relative_to_the_working_directory",
                "--test-threads=1",
            ])
            .env(RELATIVE_CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let fixture = Fixture::new("-Lplaceholder -lphp -lz -lstdc++");
    let root = fs::canonicalize(fixture.root.path()).unwrap();
    // The working directory resolves symlinks, so php-config names the
    // buildroot the way the materializer will see it.
    let buildroot = fixture.workspace.join("buildroot");
    let resolved = root.join("workspace/buildroot");
    let config = fs::read_to_string(buildroot.join("bin/php-config")).unwrap();
    fs::write(
        buildroot.join("bin/php-config"),
        config
            .replace(
                &buildroot.display().to_string(),
                &resolved.display().to_string(),
            )
            .replace("-Lplaceholder", &format!("-L{}/lib", resolved.display())),
    )
    .unwrap();
    fs::create_dir(root.join("out")).unwrap();
    // This child runs this one test, so the working directory is its own.
    std::env::set_current_dir(&root).unwrap();
    let recipe = recipe("x86_64-unknown-linux-musl");

    let prefix = static_php_cli::materialize_prefix(
        &recipe,
        &build_lock(&recipe),
        Path::new("workspace"),
        Path::new("out/stage"),
        &static_php_cli::PlatformInputs::Linux {
            compiler_sha256: DIGEST.to_string(),
        },
    )
    .unwrap();
    assert_eq!(prefix.path(), root.join("out/stage"));
    assert!(root.join("out/stage/bin/php").is_file());
}
