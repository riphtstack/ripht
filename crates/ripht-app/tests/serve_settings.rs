//! The limits and trusted proxies of `[serve]`, from every layer that sets them.

use std::ffi::OsString;
use std::fmt::Debug;
use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;

use ripht_app::{
    Config, ConfigBuilder, ConfigError, ConfigKey, ConfigOverrides, ConfigSource, ServeLimits,
};

const HEADERS: [&str; 4] = [
    "X-Forwarded-For",
    "X-Forwarded-Host",
    "X-Forwarded-Proto",
    "X-Forwarded-Port",
];

fn overrides(set: impl FnOnce(&mut ConfigOverrides)) -> ConfigOverrides {
    let mut overrides = ConfigOverrides::default();
    set(&mut overrides);
    overrides
}

fn builder(root: &Path, toml: &str) -> ConfigBuilder {
    fs::write(root.join("ripht.toml"), toml).expect("config");

    ConfigBuilder::new(root, root)
}

/// Sets `key` to 1 in the file, 2 in its variable, 3 on the command line and 4
/// in code, one layer after the other.
fn each_layer_wins<T: Debug + PartialEq>(
    key: ConfigKey,
    toml: &str,
    variable: (&str, impl Fn(usize) -> String),
    code: impl Fn(&mut ConfigOverrides, usize),
    read: impl Fn(&Config) -> T,
    expected: impl Fn(usize) -> T,
) {
    let root = tempfile::tempdir().expect("root");
    let (name, value) = variable;
    let file = || builder(root.path(), toml);
    let both = || file().environment([(OsString::from(name), OsString::from(value(2)))]);
    let flag = || both().cli(overrides(|set| code(set, 3)));
    let all = flag().overrides(overrides(|set| code(set, 4)));

    for (layer, builder) in [(1, file()), (2, both()), (3, flag()), (4, all)] {
        let config = builder.build().expect(name);
        assert_eq!(read(&config), expected(layer), "{key} of layer {layer}");

        let origin = config.origin(key);
        let mut layers: Vec<_> = origin.overridden().iter().map(|site| site.source).collect();
        layers.push(origin.winner().source);
        let order = [
            ConfigSource::Default,
            ConfigSource::File,
            ConfigSource::Environment,
            ConfigSource::Cli,
            ConfigSource::Builder,
        ];
        assert_eq!(layers, order[..=layer], "{key} of layer {layer}");
    }
}

#[test]
fn each_duration_follows_the_layers() {
    type Limit = fn(&mut ServeLimits) -> &mut Option<Duration>;
    let durations: [(_, _, _, Limit); 3] = [
        (
            ConfigKey::ConnectionIdleTimeout,
            "connection_idle_timeout",
            "RIPHT_SERVE_CONNECTION_IDLE_TIMEOUT",
            |limits| &mut limits.connection_idle_timeout,
        ),
        (
            ConfigKey::WriteTimeout,
            "write_timeout",
            "RIPHT_SERVE_WRITE_TIMEOUT",
            |limits| &mut limits.write_timeout,
        ),
        (
            ConfigKey::RequestBodyTimeout,
            "request_body_timeout",
            "RIPHT_SERVE_REQUEST_BODY_TIMEOUT",
            |limits| &mut limits.request_body_timeout,
        ),
    ];
    for (key, name, variable, limit) in durations {
        each_layer_wins(
            key,
            &format!("[serve]\n{name} = '1s'\n"),
            (variable, |layer| format!("{layer}000ms")),
            |set, layer| *limit(&mut set.limits) = Some(Duration::from_secs(layer as u64)),
            |config| *limit(&mut config.limits().clone()),
            |layer| Some(Duration::from_secs(layer as u64)),
        );
    }
}

#[test]
fn each_count_and_size_follows_the_layers() {
    type Limit = fn(&mut ServeLimits) -> &mut Option<NonZeroUsize>;
    let counts: [(_, _, _, Limit); 5] = [
        (
            ConfigKey::MaxConnections,
            "max_connections = 1",
            ("RIPHT_SERVE_MAX_CONNECTIONS", "2"),
            |limits| &mut limits.max_connections,
        ),
        (
            ConfigKey::RequestBodyLimit,
            "request_body_limit = '1'",
            ("RIPHT_SERVE_REQUEST_BODY_LIMIT", "2"),
            |limits| &mut limits.request_body_limit,
        ),
        (
            ConfigKey::RequestBodyBudget,
            "request_body_budget = 1",
            ("RIPHT_SERVE_REQUEST_BODY_BUDGET", "2"),
            |limits| &mut limits.request_body_budget,
        ),
        (
            ConfigKey::ResponseBufferLimit,
            "response_buffer_limit = 1",
            ("RIPHT_SERVE_RESPONSE_BUFFER_LIMIT", "2"),
            |limits| &mut limits.response_buffer_limit,
        ),
        (
            ConfigKey::ResponseBufferBudget,
            "response_buffer_budget = 1",
            ("RIPHT_SERVE_RESPONSE_BUFFER_BUDGET", "2"),
            |limits| &mut limits.response_buffer_budget,
        ),
    ];
    for (key, line, (variable, value), limit) in counts {
        each_layer_wins(
            key,
            &format!("[serve]\n{line}\n"),
            (variable, |_| value.to_owned()),
            |set, layer| *limit(&mut set.limits) = NonZeroUsize::new(layer),
            |config| *limit(&mut config.limits().clone()),
            NonZeroUsize::new,
        );
    }
}

#[test]
fn both_proxy_lists_follow_the_layers() {
    let toml = "[serve.trusted_proxies]\nnetworks = ['10.0.0.1']\nheaders = ['x-forwarded-host']\n";

    each_layer_wins(
        ConfigKey::TrustedProxyNetworks,
        toml,
        ("RIPHT_SERVE_TRUSTED_PROXIES_NETWORKS", |layer| {
            format!(r#"["10.0.0.{layer}"]"#)
        }),
        |set, layer| set.trusted_proxy_networks = Some(vec![format!("10.0.0.{layer}/32")]),
        |config| config.trusted_proxy_networks().to_vec(),
        |layer| vec![([10, 0, 0, layer as u8].into(), 32)],
    );
    each_layer_wins(
        ConfigKey::TrustedProxyHeaders,
        toml,
        ("RIPHT_SERVE_TRUSTED_PROXIES_HEADERS", |layer| {
            format!(r#"["{}"]"#, HEADERS[layer % 4])
        }),
        |set, layer| set.trusted_proxy_headers = Some(vec![HEADERS[layer % 4].to_owned()]),
        |config| config.trusted_proxy_headers().to_vec(),
        |layer| {
            vec![
                [
                    "x-forwarded-for",
                    "x-forwarded-host",
                    "x-forwarded-proto",
                    "x-forwarded-port",
                ][layer % 4],
            ]
        },
    );
}

#[test]
fn a_limit_nobody_sets_is_left_to_the_server() {
    let root = tempfile::tempdir().expect("root");
    let config = builder(root.path(), "").build().expect("defaults");

    assert_eq!(
        format!("{:?}", config.limits()),
        format!("{:?}", ServeLimits::default())
    );
    assert!(config.trusted_proxy_networks().is_empty());
    assert!(config.trusted_proxy_headers().is_empty());
}

#[test]
fn an_unusable_value_is_refused_by_name() {
    let root = tempfile::tempdir().expect("root");
    let durations = [
        "connection_idle_timeout",
        "write_timeout",
        "request_body_timeout",
    ];
    let sizes = [
        "request_body_limit",
        "request_body_budget",
        "response_buffer_limit",
        "response_buffer_budget",
    ];
    let unusable = [
        (
            &durations[..],
            r#"a whole number above zero with ms, s, m, or h, such as "30s""#,
            &[
                ("'0s'", r#""0s""#),
                ("30", "30"),
                ("'30'", r#""30""#),
                ("'-1s'", r#""-1s""#),
                ("'1.5s'", r#""1.5s""#),
                ("'18446744073709551615s'", r#""18446744073709551615s""#),
            ][..],
        ),
        (
            &["max_connections"][..],
            "a whole number, 1 or higher",
            &[
                ("0", "0"),
                ("-1", "-1"),
                ("1.5", "1.5"),
                ("'many'", r#""many""#),
            ][..],
        ),
        (
            &sizes[..],
            r#"a whole number of bytes above zero, or with K, M, or G, such as "128M""#,
            &[
                ("0", "0"),
                ("-1", "-1"),
                ("'0'", r#""0""#),
                ("'-1M'", r#""-1M""#),
                ("'1.5G'", r#""1.5G""#),
                ("'128MB'", r#""128MB""#),
                ("' 1M'", r#"" 1M""#),
                ("''", r#""""#),
                ("'18446744073709551616'", r#""18446744073709551616""#),
                ("'17179869184G'", r#""17179869184G""#),
                ("[1]", "a list"),
            ][..],
        ),
    ];
    for (names, accepted, values) in unusable {
        for (name, (value, shown)) in names
            .iter()
            .flat_map(|name| values.iter().map(move |value| (name, value)))
        {
            let error = builder(root.path(), &format!("[serve]\n{name} = {value}\n"))
                .build()
                .expect_err(value)
                .to_string();

            assert!(
                error.starts_with(&format!("[serve] {name} from ")),
                "{error}"
            );
            assert!(
                error.ends_with(&format!(
                    "(line 2, column {}) must be {accepted}, not {shown}",
                    name.len() + 4
                )),
                "{error}"
            );
        }
    }
}

#[test]
fn a_timeout_from_code_is_checked_too() {
    let root = tempfile::tempdir().expect("root");

    for timeout in [Duration::ZERO, Duration::from_micros(1500), Duration::MAX] {
        let error = ConfigBuilder::new(root.path(), root.path())
            .overrides(overrides(|set| {
                set.limits.connection_idle_timeout = Some(timeout)
            }))
            .build()
            .expect_err("unusable timeout");

        assert!(
            matches!(
                &error,
                ConfigError::InvalidValue { key: ConfigKey::ConnectionIdleTimeout, value: Some(value), .. }
                    if **value == *format!("{timeout:?}")
            ),
            "{error}"
        );
    }
}

#[test]
fn a_proxy_list_names_the_entry_it_refuses() {
    let root = tempfile::tempdir().expect("root");
    let networks =
        r#"a list of networks and IP addresses in quotes, such as ["10.0.0.0/8", "::1"]"#;
    let headers = r#"a list of X-Forwarded-For, X-Forwarded-Host, X-Forwarded-Proto and X-Forwarded-Port in quotes, such as ["X-Forwarded-For"]"#;

    for (name, accepted, value, shown) in [
        (
            "NETWORKS",
            networks,
            r#"["::1", "10.0.0.0/33"]"#,
            r#""10.0.0.0/33""#,
        ),
        (
            "NETWORKS",
            networks,
            r#"["proxy.example.com"]"#,
            r#""proxy.example.com""#,
        ),
        ("NETWORKS", networks, r#"["10.0.0.0/"]"#, r#""10.0.0.0/""#),
        (
            "NETWORKS",
            networks,
            r#"["10.0.0.0/+8"]"#,
            r#""10.0.0.0/+8""#,
        ),
        ("NETWORKS", networks, r#"["::/129"]"#, r#""::/129""#),
        (
            "NETWORKS",
            networks,
            r#"["::ffff:10.0.0.0/8"]"#,
            r#""::ffff:10.0.0.0/8""#,
        ),
        ("NETWORKS", networks, r#"[""]"#, r#""""#),
        ("NETWORKS", networks, "10.0.0.0/8", r#""10.0.0.0/8""#),
        (
            "HEADERS",
            headers,
            r#"["X-Forwarded-For", "X-Real-IP"]"#,
            r#""X-Real-IP""#,
        ),
        ("HEADERS", headers, "[1]", r#""[1]""#),
    ] {
        let variable = format!("RIPHT_SERVE_TRUSTED_PROXIES_{name}");
        let error = ConfigBuilder::new(root.path(), root.path())
            .environment([(OsString::from(&variable), OsString::from(value))])
            .build()
            .expect_err(value);

        assert_eq!(
            error.to_string(),
            format!(
                "[serve.trusted_proxies] {} from the environment variable {variable} must be {accepted}, not {shown}",
                name.to_ascii_lowercase()
            )
        );
    }
}

#[test]
fn one_proxy_list_without_the_other_is_refused() {
    let root = tempfile::tempdir().expect("root");
    let file = dunce::canonicalize(root.path())
        .expect("root")
        .join("ripht.toml");
    let error = builder(
        root.path(),
        "[serve.trusted_proxies]\nnetworks = ['10.0.0.0/8']\n",
    )
    .build()
    .expect_err("networks alone");

    assert_eq!(
        error.to_string(),
        format!(
            "[serve.trusted_proxies] networks from {} (line 2, column 12) does nothing without [serve.trusted_proxies] headers",
            file.display()
        )
    );
    assert_eq!(error.code(), "config_trusted_proxies_incomplete");

    let error = builder(root.path(), "")
        .cli(overrides(|set| {
            set.trusted_proxy_headers = Some(vec!["X-Forwarded-For".into()])
        }))
        .build()
        .expect_err("headers alone");
    assert_eq!(
        error.to_string(),
        "[serve.trusted_proxies] headers from the command line does nothing without [serve.trusted_proxies] networks"
    );
}

#[test]
fn an_empty_proxy_list_turns_lower_layers_off() {
    let root = tempfile::tempdir().expect("root");
    let toml =
        "[serve.trusted_proxies]\nnetworks = ['10.0.0.0/8']\nheaders = ['X-Forwarded-For']\n";
    let config = builder(root.path(), toml)
        .environment([("RIPHT_SERVE_TRUSTED_PROXIES_NETWORKS".into(), "[]".into())])
        .build()
        .expect("no proxies");

    assert!(config.trusted_proxy_networks().is_empty());
}
