//! No process-wide mutable state in Ripht's crates without a recorded reason.
//!
//! Every `crates/*/src/**/*.rs` file is scanned. A `static` passes when its type is plain
//! (a number, a `bool`, a `&str`) or an immutable table PHP points into (an array or slice of
//! [`TABLE_ROWS`]). Anything else is refused unless [`KEPT`] lists it and the comment above it
//! carries the listed phrase: a type naming interior mutability or a raw pointer, a named type
//! that may hide either, every `static mut`, and every `static` declared in a `thread_local!`.
//! Every `unsafe impl Send` or `unsafe impl Sync` is refused the same way, except on the
//! [`TABLE_ROWS`] PHP reads. Statics in `extern` blocks, in `#[cfg(test)]` items, and in test
//! files (`tests.rs`, `*_tests.rs`) are skipped.

use std::path::{Path, PathBuf};

/// The phrase an engine or OS mirror carries: the engine or the operating system keeps one
/// of these per process, so the value has one per process too.
const MIRRORS: &str = "mirrors";

/// `(file, static or type, a phrase its comment must carry)`.
const KEPT: [(&str, &str, &str); 56] = [
    // The engine: PHP keeps one engine per process.
    ("ripht-php-sapi/src/sapi/mod.rs", "PHP_INIT_RESULT", MIRRORS),
    ("ripht-php-sapi/src/sapi/mod.rs", "SAPI_CONFIG", MIRRORS),
    ("ripht-php-sapi/src/sapi/mod.rs", "RESOLVED_CONFIG", MIRRORS),
    (
        "ripht-php-sapi/src/sapi/mod.rs",
        "ENGINE_STARTUP_BEGUN",
        MIRRORS,
    ),
    (
        "ripht-php-sapi/src/sapi/mod.rs",
        "ENGINE_SHUT_DOWN",
        MIRRORS,
    ),
    ("ripht-php-sapi/src/sapi/mod.rs", "ENGINE_RETIRED", MIRRORS),
    ("ripht-php-sapi/src/sapi/mod.rs", "OCCUPANCY", MIRRORS),
    ("ripht-php-sapi/src/sapi/mod.rs", "TRACE_TABLE", MIRRORS),
    (
        "ripht-php-sapi/src/sapi/process_title.rs",
        "CAPTURED",
        MIRRORS,
    ),
    (
        "ripht-php-sapi/src/sapi/mod.rs",
        "REFUSED_INI_DIRECTIVE",
        MIRRORS,
    ),
    (
        "ripht-php-sapi/src/sapi/executor.rs",
        "LAST_THREAD",
        MIRRORS,
    ),
    (
        "ripht-php-sapi/src/sapi/native/class.rs",
        "RawClass",
        "nothing writes through",
    ),
    (
        "ripht-php-sapi/src/sapi/native/startup.rs",
        "STARTUP_HOOK",
        MIRRORS,
    ),
    ("ripht/src/extension/floor/process.rs", "ENTERED", MIRRORS),
    ("ripht/src/php_function.rs", "APP_REGISTRATION", MIRRORS),
    ("ripht/src/app/request.rs", "ENGINE_SETUP", MIRRORS),
    // The operating system: one signal disposition, child table, descriptor table, console,
    // terminal, and heap per process.
    (
        "ripht-php-sapi/src/sapi/signal_action.rs",
        "BLOCKED",
        MIRRORS,
    ),
    (
        "ripht-php-sapi/src/sapi/signal_action.rs",
        "REGISTERED",
        MIRRORS,
    ),
    ("ripht/src/extension/floor/signals.rs", "OWNER_PID", MIRRORS),
    ("ripht/src/extension/floor/signals.rs", "FIRST", MIRRORS),
    (
        "ripht/src/extension/floor/signals.rs",
        "ANNOUNCE_FORCED_EXIT",
        MIRRORS,
    ),
    (
        "ripht/src/extension/floor/signals.rs",
        "BEFORE_FORCED_EXIT",
        MIRRORS,
    ),
    (
        "ripht/src/extension/floor/signals.rs",
        "PIPE_WRITE",
        MIRRORS,
    ),
    ("ripht/src/extension/floor/signals.rs", "STATE", MIRRORS),
    (
        "ripht/src/extension/floor/signals.rs",
        "OBSERVATION",
        MIRRORS,
    ),
    ("ripht/src/extension/floor/signals.rs", "WATCHING", MIRRORS),
    (
        "ripht/src/extension/floor/children/running.rs",
        "TABLE",
        MIRRORS,
    ),
    (
        "ripht/src/extension/floor/children/windows.rs",
        "CHILDREN_JOB",
        MIRRORS,
    ),
    ("ripht-php-worker/src/template.rs", "CHILD_EXITED", MIRRORS),
    ("ripht-php-worker/src/worker.rs", "SHUTDOWN_HOST", MIRRORS),
    ("ripht-php-worker/src/worker.rs", "CONSOLE_CLOSING", MIRRORS),
    (
        "ripht-php-worker/src/worker.rs",
        "DEFERRED_SHUTDOWN_PID",
        MIRRORS,
    ),
    (
        "ripht/src/extension/floor/sys/unix.rs",
        "STD_FLAGS",
        MIRRORS,
    ),
    (
        "ripht/src/extension/floor/sys/windows_std.rs",
        "STDIN",
        MIRRORS,
    ),
    (
        "ripht/src/extension/floor/sys/windows_std.rs",
        "STDOUT",
        MIRRORS,
    ),
    (
        "ripht/src/extension/floor/sys/windows_std.rs",
        "STDERR",
        MIRRORS,
    ),
    (
        "ripht/src/extension/floor/sys/windows_std.rs",
        "PHP_ENDS",
        MIRRORS,
    ),
    ("ripht-host/src/process.rs", "SPAWNS", MIRRORS),
    (
        "ripht-host/src/process/inheritance.rs",
        "OPEN_FILE_LIMIT",
        MIRRORS,
    ),
    (
        "ripht-host/src/process/inheritance.rs",
        "HANGUP_WAS_IGNORED",
        MIRRORS,
    ),
    (
        "ripht-host/src/process/registry/leader.rs",
        "GROUPS",
        MIRRORS,
    ),
    ("ripht/src/serve.rs", "SERVERS", MIRRORS),
    (
        "ripht-host/src/process/events/macos.rs",
        "SIGNAL_AUTHORITY_OWNER",
        MIRRORS,
    ),
    (
        "ripht-host/src/process/events/linux.rs",
        "SIGNAL_AUTHORITY_OWNER",
        MIRRORS,
    ),
    ("ripht/src/alloc.rs", "PROCESS", MIRRORS),
    ("ripht/src/alloc.rs", "NEXT_SHARD", MIRRORS),
    ("ripht/src/alloc.rs", "SHARD", MIRRORS),
    (
        "ripht-cli/src/main.rs",
        "ALLOCATOR",
        "`#[global_allocator]`",
    ),
    ("ripht-cli/src/terminal_signals.rs", "CONSOLES", MIRRORS),
    (
        "ripht-cli/src/terminal_signals.rs",
        "CONSOLE_CLOSED",
        MIRRORS,
    ),
    ("ripht-cli/src/terminal_signals.rs", "OPENER", MIRRORS),
    ("ripht-cli/src/terminal_signals.rs", "WATCHER", MIRRORS),
    ("ripht-cli/src/waiting.rs", "ANNOUNCED", MIRRORS),
    ("ripht-terminal/src/raw_mode.rs", "TERMINAL_LEASE", MIRRORS),
    (
        "ripht-terminal/src/alt_screen.rs",
        "ALT_SCREEN_LEASE",
        MIRRORS,
    ),
    // A leak's index: the leaked copies live for the process, so their index does.
    ("ripht-console/src/session.rs", "GLYPHS", "process-lifetime"),
];

/// Rows of an immutable table PHP points into. Each may carry `unsafe impl Sync` (and
/// `Send`), because PHP keeps pointers into rows nothing writes.
const TABLE_ROWS: [&str; 5] = [
    "Function",
    "NativeFunction",
    "ArgInfo",
    "ArgInfoHeader",
    "zend_function_entry",
];

/// Types a static may have without an owner: they hold no state that can change.
const PLAIN: [&str; 14] = [
    "bool",
    "char",
    "u8",
    "u16",
    "u32",
    "u64",
    "u128",
    "usize",
    "i8",
    "i16",
    "i32",
    "i64",
    "&str",
    "&'static str",
];

/// Words that name interior mutability or a raw pointer.
const MUTABLE: [&str; 11] = [
    "Mutex",
    "RwLock",
    "OnceLock",
    "OnceCell",
    "LazyLock",
    "Atomic",
    "Cell",
    "RefCell",
    "UnsafeCell",
    "*const",
    "*mut",
];

#[derive(Debug)]
struct Found {
    name: String,
    line: usize,
    /// Its type as written, or `unsafe impl` for an impl.
    typed: String,
    /// `static mut`, declared in a `thread_local!`, or an `unsafe impl Send`/`Sync`.
    always_refused: bool,
    comment: String,
}

impl Found {
    fn passes_without_owner(&self) -> bool {
        if self.always_refused {
            return false;
        }

        if MUTABLE.iter().any(|word| self.typed.contains(word)) {
            return false;
        }

        let typed = self.typed.as_str();
        let element = typed
            .strip_prefix("&'static ")
            .or_else(|| typed.strip_prefix('&'))
            .unwrap_or(typed)
            .trim();
        let element = element
            .strip_prefix('[')
            .map(|rest| {
                rest.split_once(';')
                    .map_or_else(|| rest.trim_end_matches(']'), |(row, _)| row)
                    .trim()
            })
            .unwrap_or(element);

        PLAIN.contains(&typed) || PLAIN.contains(&element) || TABLE_ROWS.contains(&element)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Block {
    Extern,
    ThreadLocal,
    Test,
}

/// Every `static` and `unsafe impl Send`/`Sync` in `source` outside `extern` and test blocks.
fn found(source: &str) -> Vec<Found> {
    let lines: Vec<&str> = source.lines().collect();
    let mut found = Vec::new();
    let mut open: Option<(Block, usize, i32)> = None;

    for (index, line) in lines.iter().enumerate() {
        let mut inline_test = false;

        if open.is_none() {
            let trimmed = line.trim();

            if line.contains("thread_local!") {
                open = Some((Block::ThreadLocal, index, 0));
            } else if trimmed.contains("extern")
                && !trimmed.contains(" fn ")
                && trimmed.ends_with('{')
            {
                open = Some((Block::Extern, index, 0));
            } else if is_test_attribute(trimmed) {
                inline_test = !strip_attributes(trimmed).is_empty();

                if !inline_test && !trimmed.ends_with(';') {
                    open = Some((Block::Test, index, 0));
                }
            }
        }

        if let Some((_, _, depth)) = open.as_mut() {
            *depth += braces(line);
        }

        let block = open.map(|(block, at, _)| (block, at));

        match (inline_test, block.map(|(block, _)| block)) {
            (true, _) => {}
            (_, Some(Block::Extern | Block::Test)) => {}
            (false, _) => {
                if let Some((name, rest)) = declared(line) {
                    let local = block.map(|(_, at)| at);
                    let text = std::iter::once(rest)
                        .chain(lines[index + 1..].iter().copied())
                        .collect::<Vec<_>>()
                        .join(" ");

                    found.push(Found {
                        name,
                        line: index + 1,
                        typed: type_of(&text),
                        always_refused: local.is_some() || line.contains("static mut "),
                        comment: comment_above(&lines, local.unwrap_or(index)),
                    });
                } else if let Some(name) = unsafe_impl(line) {
                    found.push(Found {
                        name,
                        line: index + 1,
                        typed: "unsafe impl".to_string(),
                        always_refused: true,
                        comment: comment_above(&lines, index),
                    });
                }
            }
        }

        let closes = match open {
            // A test attribute's item ends at its closing brace, or at the `;` of a
            // one-line item such as `#[cfg(test)] static X: …;` or `mod tests;`.
            Some((Block::Test, at, depth)) => {
                at != index
                    && !line.trim().starts_with("#[")
                    && (depth <= 0 && (line.contains('}') || line.trim_end().ends_with(';')))
            }
            Some((_, at, depth)) => at != index && depth <= 0,
            None => false,
        };

        if closes {
            open = None;
        }
    }

    found
}

fn is_test_attribute(line: &str) -> bool {
    line.starts_with("#[cfg(test)]") || line.starts_with("#[cfg(all(test")
}

/// Removes complete attributes that precede an item on the same line.
fn strip_attributes(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start();

        if !trimmed.starts_with("#[") {
            return trimmed;
        }

        let mut depth = 0_u32;
        let mut end = None;

        for (index, character) in trimmed.char_indices() {
            match character {
                '[' => depth += 1,
                ']' => {
                    depth = depth.saturating_sub(1);

                    if depth == 0 {
                        end = Some(index + character.len_utf8());
                        break;
                    }
                }
                _ => {}
            }
        }

        let Some(end) = end else {
            return trimmed;
        };

        line = &trimmed[end..];
    }
}

/// The type in `text`, up to the first `=` or `;` outside brackets.
fn type_of(text: &str) -> String {
    let mut depth = 0_i32;
    let mut previous = ' ';
    let mut end = text.len();

    for (at, character) in text.char_indices() {
        match character {
            '[' | '(' | '{' | '<' => depth += 1,
            ']' | ')' | '}' => depth -= 1,
            '>' if previous != '-' => depth -= 1,
            '=' | ';' if depth == 0 => {
                end = at;
                break;
            }
            _ => {}
        }
        previous = character;
    }

    text[..end].split_whitespace().collect::<Vec<_>>().join(" ")
}

fn braces(line: &str) -> i32 {
    let code = line.split("//").next().unwrap_or_default();

    code.chars().fold(0, |depth, character| match character {
        '{' => depth + 1,
        '}' => depth - 1,
        _ => depth,
    })
}

/// `static NAME: …` (any visibility, `mut` or not): the name and the text after the colon.
fn declared(line: &str) -> Option<(String, &str)> {
    let mut rest = strip_attributes(line);

    if rest.starts_with("//") {
        return None;
    }

    if let Some(after) = rest.strip_prefix("pub") {
        rest = after.trim_start();

        if rest.starts_with('(') {
            rest = rest[rest.find(')')? + 1..].trim_start();
        }
    }

    rest = rest.strip_prefix("static ")?.trim_start();
    rest = rest.strip_prefix("mut ").unwrap_or(rest).trim_start();

    let (name, typed) = rest.split_once(':')?;
    let name = name.trim();
    let named = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');

    named.then(|| (name.to_owned(), typed))
}

/// `unsafe impl Send for T` or `unsafe impl Sync for T`: the type's name.
fn unsafe_impl(line: &str) -> Option<String> {
    let rest = strip_attributes(line).strip_prefix("unsafe impl")?;
    let rest = rest.trim_start();
    let rest = rest
        .strip_prefix("Send for ")
        .or_else(|| rest.strip_prefix("Sync for "))?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();

    (!name.is_empty()).then_some(name)
}

/// The `//` lines directly above `index`, skipping attributes.
fn comment_above(lines: &[&str], index: usize) -> String {
    lines[..index]
        .iter()
        .rev()
        .map(|line| line.trim_start())
        .skip_while(|line| line.starts_with("#["))
        .take_while(|line| line.starts_with("//"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What `file` declares that this test refuses.
fn refusals(file: &str, source: &str) -> Vec<String> {
    found(source)
        .into_iter()
        .filter_map(|found| {
            let kept = KEPT
                .iter()
                .find(|(path, name, _)| *path == file && *name == found.name);
            let row_impl =
                found.typed == "unsafe impl" && TABLE_ROWS.contains(&found.name.as_str());

            match kept {
                Some((_, _, phrase)) if !found.comment.contains(phrase) => Some(format!(
                    "{file}:{} {} is kept, but its comment does not carry \"{phrase}\"",
                    found.line, found.name
                )),
                Some(_) => None,
                None if row_impl || found.passes_without_owner() => None,
                None => Some(format!(
                    "{file}:{} {} ({}) holds process-wide state: give it an owner",
                    found.line, found.name, found.typed
                )),
            }
        })
        .collect()
}

/// Every Rust source file under `crates/*/src`, relative to `crates/`.
fn sources() -> Vec<(String, PathBuf)> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the ripht crate sits in crates/");
    let mut roots: Vec<PathBuf> = std::fs::read_dir(crates)
        .expect("the crates directory")
        .map(|entry| entry.expect("a crate").path().join("src"))
        .filter(|path| path.is_dir())
        .collect();
    let mut files = Vec::new();

    while let Some(directory) = roots.pop() {
        for entry in std::fs::read_dir(&directory).expect("a source directory") {
            let path = entry.expect("an entry").path();
            let stem = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();

            if path.is_dir() {
                roots.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs")
                && stem != "tests"
                && !stem.ends_with("_tests")
            {
                let relative = path.strip_prefix(crates).expect("under crates/");
                let relative = relative.to_string_lossy().replace('\\', "/");

                files.push((relative, path));
            }
        }
    }

    files
}

#[test]
fn every_static_that_holds_state_is_kept_with_its_reason() {
    let mut refused = Vec::new();
    let mut declared = Vec::new();

    for (file, path) in sources() {
        let source = std::fs::read_to_string(&path).expect("a readable source");

        refused.extend(refusals(&file, &source));
        declared.extend(
            found(&source)
                .into_iter()
                .map(|found| (file.clone(), found.name)),
        );
    }

    refused.sort();

    assert!(refused.is_empty(), "{refused:#?}");

    for (file, name, _) in KEPT {
        assert!(
            declared
                .iter()
                .any(|(at, found)| at == file && found == name),
            "{file} no longer declares {name}: take it off the kept list"
        );
    }
}

const FIXTURE: &str = r#"
/// Immutable rows Zend points into.
static ROWS: [ArgInfo; 2] = [ArgInfo::new(1), ArgInfo::new(2)];
pub(crate) static METHODS: [Function; 1] = [function()];
static NAMES: [&str; 1] = ["a"];
static LIMIT: u64 = 7;
static NEXT: AtomicU64 = AtomicU64::new(0);
static mut BYTES: [u8; 4] = [0; 4];
static PROBE: Mutex<u8> = Mutex::new(0);
static COUNTER: Counter = Counter::new();
static POINTER: *const u8 = std::ptr::null();
static CACHE: LazyLock<Mutex<HashMap<String, u8>>> =
    LazyLock::new(Mutex::default);
#[allow(dead_code)] static ATTRIBUTED: Mutex<()> = Mutex::new(());
#[cfg(any(test, windows))] static MIXED_CFG: AtomicU64 = AtomicU64::new(0);
#[cfg(test)] static INLINE_TEST_ONLY: AtomicU64 = AtomicU64::new(0);
thread_local! {
    static SEEN: u8 = 0;
}
unsafe extern "C" {
    static mut zend_compile_file: Option<Compile>;
}
unsafe impl Sync for ArgInfo {}
unsafe impl Send for Holder {}
fn later() {
    static INSIDE: OnceLock<u8> = OnceLock::new();
}
#[cfg(test)]
static TEST_ONLY: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
mod tests {
    static ALSO_TEST: Mutex<()> = Mutex::new(());
}
static AFTER: Mutex<()> = Mutex::new(());
"#;

#[test]
fn a_plain_static_or_table_passes_and_state_is_refused() {
    let refused: Vec<String> = refusals("fixture.rs", FIXTURE)
        .iter()
        .map(|refusal| refusal.split(' ').nth(1).unwrap_or_default().to_owned())
        .collect();

    assert_eq!(
        refused,
        [
            "NEXT",
            "BYTES",
            "PROBE",
            "COUNTER",
            "POINTER",
            "CACHE",
            "ATTRIBUTED",
            "MIXED_CFG",
            "SEEN",
            "Holder",
            "INSIDE",
            "AFTER"
        ]
    );
}

#[test]
fn only_a_configuration_that_requires_test_is_skipped() {
    assert!(is_test_attribute("#[cfg(test)]"));
    assert!(is_test_attribute("#[cfg(all(test, unix))]"));
    assert!(!is_test_attribute("#[cfg(any(test, windows))]"));
}

#[test]
fn a_kept_static_needs_its_phrase_in_its_comment() {
    let bare = "static TABLE: Mutex<Table> = Mutex::new(Table::new());\n";
    let reasoned = "/// One child table per process; this mirrors it.\n\
                    static TABLE: Mutex<Table> = Mutex::new(Table::new());\n";
    let file = "ripht/src/extension/floor/children/running.rs";

    assert_eq!(refusals(file, bare).len(), 1);
    assert!(refusals(file, reasoned).is_empty());
    assert_eq!(
        refusals("elsewhere.rs", reasoned).len(),
        1,
        "kept in its own file only"
    );
}
