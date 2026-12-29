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
    let durations: [(_, _, _, Limit); 4] = [
        (
            ConfigKey::RequestTimeout,
            "request_timeout",
            "RIPHT_SERVE_REQUEST_TIMEOUT",
            |limits| &mut limits.request_timeout,
        ),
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
        "request_timeout",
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
fn a_value_that_is_too_large_names_the_maximum() {
    let root = tempfile::tempdir().expect("root");
    let most = usize::MAX.to_string();
    let one_more = (usize::MAX as u128 + 1).to_string();

    for (name, value, maximum) in [
        ("workers", "4294967296", "4294967295"),
        ("max_connections", &one_more, &most),
        ("request_timeout", "1000001h", "1000000h"),
        ("connection_idle_timeout", "1000001h", "1000000h"),
        ("write_timeout", "18446744073709551616ms", "1000000h"),
        ("request_body_timeout", "18446744073709551615s", "1000000h"),
        ("request_body_limit", "134217729", "128M"),
        ("request_body_limit", "17179869184G", "128M"),
        ("response_buffer_limit", "129M", "128M"),
        ("request_body_budget", "17179869184G", &most),
        ("response_buffer_budget", &one_more, &most),
    ] {
        let variable = format!("RIPHT_SERVE_{}", name.to_ascii_uppercase());
        let error = ConfigBuilder::new(root.path(), root.path())
            .environment([(OsString::from(&variable), OsString::from(value))])
            .build()
            .expect_err(value);

        assert_eq!(
            error.to_string(),
            format!(
                "[serve] {name} from the environment variable {variable} must be {maximum} or less, not {value:?}"
            )
        );
    }

    for (line, refused) in [
        ("workers = 4294967296", "4294967295 or less, not 4294967296"),
        (
            "request_body_limit = 134217729",
            "128M or less, not 134217729",
        ),
        ("response_buffer_limit = '1G'", r#"128M or less, not "1G""#),
    ] {
        let error = builder(root.path(), &format!("[serve]\n{line}\n"))
            .build()
            .expect_err(line)
            .to_string();

        assert!(error.ends_with(&format!(") must be {refused}")), "{error}");
    }

    let error = builder(root.path(), "")
        .overrides(overrides(|set| {
            set.limits.response_buffer_limit = NonZeroUsize::new(1 << 30)
        }))
        .build()
        .expect_err("1 GiB from code");
    assert_eq!(
        error.to_string(),
        "[serve] response_buffer_limit from code must be 128M or less, not 1073741824"
    );
}

/// A budget may be larger than any one body.
#[test]
fn the_maximum_itself_is_taken() {
    let root = tempfile::tempdir().expect("root");
    let toml = "[serve]\nrequest_body_limit = '128M'\nresponse_buffer_limit = 134217728\n\
        request_body_budget = '4G'\nwrite_timeout = '1000000h'\n";
    let config = builder(root.path(), toml).build().expect("largest values");
    let limits = config.limits();

    assert_eq!(limits.request_body_limit, limits.response_buffer_limit);
    assert_eq!(limits.request_body_budget, NonZeroUsize::new(4 << 30));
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
fn a_list_names_the_entry_it_refuses() {
    let root = tempfile::tempdir().expect("root");
    let network = r#"an IP address or network in quotes, such as "10.0.0.0/8""#;
    let header =
        "X-Forwarded-For, X-Forwarded-Host, X-Forwarded-Proto, or X-Forwarded-Port in quotes";
    let refused_by_variable = |name: &str, value: &str| {
        let variable = format!("RIPHT_SERVE_TRUSTED_PROXIES_{}", name.to_ascii_uppercase());
        let error = ConfigBuilder::new(root.path(), root.path())
            .environment([(OsString::from(&variable), OsString::from(value))])
            .build()
            .expect_err(value);

        (
            format!("the environment variable {variable}"),
            error.to_string(),
        )
    };

    for (name, value, entry, expected, shown) in [
        (
            "networks",
            r#"["::1", "10.0.0.0/33"]"#,
            2,
            network,
            r#""10.0.0.0/33""#,
        ),
        (
            "networks",
            r#"["proxy.example.com"]"#,
            1,
            network,
            r#""proxy.example.com""#,
        ),
        ("networks", r#"["10.0.0.0/"]"#, 1, network, r#""10.0.0.0/""#),
        (
            "networks",
            r#"["10.0.0.0/+8"]"#,
            1,
            network,
            r#""10.0.0.0/+8""#,
        ),
        ("networks", r#"["::/129"]"#, 1, network, r#""::/129""#),
        (
            "networks",
            r#"["::ffff:10.0.0.0/8"]"#,
            1,
            network,
            r#""::ffff:10.0.0.0/8""#,
        ),
        ("networks", r#"[""]"#, 1, network, r#""""#),
        ("networks", r#"["10.0.0.0/8", 5]"#, 2, network, "5"),
        ("networks", r#"[["10.0.0.0/8"]]"#, 1, network, "a list"),
        ("networks", r#"["::1", {"a": 1}]"#, 2, network, "a table"),
        (
            "headers",
            r#"["X-Forwarded-For", "X-Real-IP"]"#,
            2,
            header,
            r#""X-Real-IP""#,
        ),
        ("headers", "[1]", 1, header, "1"),
    ] {
        let (variable, error) = refused_by_variable(name, value);

        assert_eq!(
            error,
            format!(
                "[serve.trusted_proxies] {name} entry {entry} from {variable} must be {expected}, not {shown}"
            )
        );
    }

    let (variable, error) = refused_by_variable("networks", "10.0.0.0/8");
    assert_eq!(
        error,
        format!(
            r#"[serve.trusted_proxies] networks from {variable} must be a list of IP addresses and networks in quotes, such as ["10.0.0.0/8", "::1"], not "10.0.0.0/8""#
        )
    );

    for (value, shown) in [
        ("['::1', 5]", "5"),
        ("['::1', '10.0.0.0/33']", r#""10.0.0.0/33""#),
        ("['::1', ['::1']]", "a list"),
        ("['::1', { a = 1 }]", "a table"),
    ] {
        let error = builder(
            root.path(),
            &format!("[serve.trusted_proxies]\nnetworks = {value}\n"),
        )
        .build()
        .expect_err(value)
        .to_string();

        assert!(
            error.starts_with("[serve.trusted_proxies] networks entry 2 from ")
                && error.ends_with(&format!(
                    "(line 2, column 12) must be {network}, not {shown}"
                )),
            "{error}"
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
