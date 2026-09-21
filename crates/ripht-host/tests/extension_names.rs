//! `WorkerRuntimeIdentity` validates extension names inline because the protocol
//! crate has no manifest dependency. Both spellings of the rule must accept and
//! refuse exactly the same names.

use ripht_host::{PhpExtensionName, WorkerRuntimeIdentity};

fn wire_accepts(name: &str) -> bool {
    WorkerRuntimeIdentity::try_new("fingerprint", "8.5.10", vec![name.to_string()]).is_ok()
}

fn corpus() -> Vec<String> {
    let mut names = [
        "",
        "curl",
        "pdo_mysql",
        "zlib2",
        "a_b",
        "_",
        "0",
        "ext-",
        "ext-curl",
        "ext_curl",
        "Curl",
        "CURL",
        "pdo-mysql",
        "zlib.x",
        " curl",
        "curl ",
        "cu rl",
        "curl\n",
        "cu\0rl",
        "é",
        "日本",
        "ａbc",
        "curl\u{202e}",
    ]
    .map(str::to_string)
    .to_vec();

    for code in 0u8..128 {
        let character = char::from(code);
        names.push(character.to_string());
        names.push(format!("a{character}"));
        names.push(format!("{character}a"));
    }

    names
}

#[test]
fn the_wire_check_and_the_newtype_accept_and_refuse_the_same_names() {
    let corpus = corpus();

    for name in &corpus {
        assert_eq!(
            PhpExtensionName::new(name.as_str()).is_ok(),
            wire_accepts(name),
            "{name:?}"
        );
    }

    let accepted = corpus
        .iter()
        .filter(|name| PhpExtensionName::new(name.as_str()).is_ok())
        .count();
    assert!(accepted > 0 && accepted < corpus.len());
}
