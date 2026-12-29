//! Trusted reverse-proxy header handling (`X-Forwarded-*`).
//!
//! When Ripht sits behind nginx, Caddy, or a cloud load balancer, every TCP
//! connection arrives from the proxy's IP address over plain HTTP, so PHP sees
//! the proxy in `$_SERVER['REMOTE_ADDR']` and `HTTPS` off unless trusted
//! forwarded headers are applied.
//!
//! Because any untrusted client can send spoofed `X-Forwarded-*` headers,
//! [`TrustedProxies`] enforces two strict gates before rewriting request
//! metadata:
//!
//! 1. **The immediate TCP peer must be inside a configured [`ProxyNetwork`].**
//!    Forwarded headers from any other peer are ignored completely.
//! 2. **Only explicitly listed [`ForwardedHeader`]s are read.** A header not
//!    listed is ignored even from a trusted peer, so a proxy that sets three
//!    headers cannot have a client-supplied fourth header believed on its
//!    behalf.
//!
//! # Deployment rule
//!
//! Only list headers that your proxy unconditionally overwrites (or, for
//! `X-Forwarded-For`, appends to). A header a proxy passes through untouched is
//! client input arriving from a trusted IP address and cannot be distinguished
//! from the proxy's own header.
//!
//! # Why `X-Forwarded-For` is walked from right to left
//!
//! Proxies append hops left to right (e.g. nginx's `$proxy_add_x_forwarded_for`),
//! so a client-forged header always appears on the left. [`TrustedProxies`] walks
//! from the rightmost hop, skips hops belonging to trusted networks, and
//! selects the first untrusted IP address, or the leftmost where all are trusted —
//! matching nginx's `real_ip_recursive` and RFC 7239.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU16;
use std::ops::RangeInclusive;

use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::header::HOST;
use axum::http::uri::{Authority, Scheme};

use crate::ConnectionMetadata;

/// A forwarded header a trusted proxy is permitted to set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ForwardedHeader {
    /// `x-forwarded-for` — the client address the proxy observed.
    For,
    /// `x-forwarded-host` — the authority the client asked for.
    Host,
    /// `x-forwarded-proto` — whether the client's leg was TLS.
    Proto,
    /// `x-forwarded-port` — the port the client connected to, for `SERVER_PORT`
    /// and, unless it is the scheme's default port, `HTTP_HOST`.
    Port,
}

impl ForwardedHeader {
    /// The header's wire name, lowercased.
    ///
    /// A host that reports its own configuration should render it from here
    /// rather than from a second list, so what it publishes and what it
    /// enforces cannot drift apart.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::For => "x-forwarded-for",
            Self::Host => "x-forwarded-host",
            Self::Proto => "x-forwarded-proto",
            Self::Port => "x-forwarded-port",
        }
    }
}

/// One network whose members are trusted to speak for their clients.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProxyNetwork {
    addr: IpAddr,
    prefix: u8,
}

impl ProxyNetwork {
    /// Creates a network from an address and prefix length.
    ///
    /// An IPv4-mapped network is the IPv4 network it names: `::ffff:10.0.0.0/104`
    /// is `10.0.0.0/8`.
    ///
    /// # Errors
    ///
    /// When the prefix is longer than the address, or when an IPv4-mapped
    /// address has a prefix under 96, which would take in addresses that are not
    /// IPv4.
    pub fn new(addr: IpAddr, prefix: u8) -> Result<Self, ProxyNetworkError> {
        let allowed = allowed_prefixes(addr);
        if !allowed.contains(&prefix) {
            return Err(ProxyNetworkError { addr, prefix });
        }

        Ok(Self {
            addr: unmap(addr),
            prefix: prefix - allowed.start(),
        })
    }

    /// Whether `ip` falls inside this network.
    ///
    /// Mixed families never match: a v4 proxy does not vouch for a v6 peer.
    /// A v4-mapped v6 address is not a mixed family — `::ffff:127.0.0.1` *is*
    /// `127.0.0.1`, and a dual-stack listener reports every v4 peer that way.
    /// Without that, a host listening on `[::]` silently trusts nobody and
    /// attributes every request to its own proxy.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, unmap(ip)) {
            (IpAddr::V4(network), IpAddr::V4(candidate)) => {
                let mask = mask_v4(self.prefix);

                u32::from(network) & mask == u32::from(candidate) & mask
            }
            (IpAddr::V6(network), IpAddr::V6(candidate)) => {
                let mask = mask_v6(self.prefix);

                u128::from(network) & mask == u128::from(candidate) & mask
            }
            _ => false,
        }
    }

    /// The network in CIDR notation, with an IPv4-mapped address as IPv4.
    ///
    /// Echoes the address it was built from rather than the network base, so
    /// `10.1.2.3/8` renders as written, and two networks that match identically
    /// can render differently.
    #[must_use]
    pub fn as_cidr(&self) -> String {
        format!("{}/{}", self.addr, self.prefix)
    }
}

/// A prefix length its address cannot have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProxyNetworkError {
    addr: IpAddr,
    prefix: u8,
}

impl ProxyNetworkError {
    /// The address whose prefix was refused, so a caller can name the entry.
    #[must_use]
    pub const fn address(&self) -> IpAddr {
        self.addr
    }

    /// The prefix length that was refused.
    #[must_use]
    pub const fn prefix(&self) -> u8 {
        self.prefix
    }
}

impl std::fmt::Display for ProxyNetworkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let allowed = allowed_prefixes(self.addr);

        write!(
            f,
            "{}/{}: prefix length must be {} to {}",
            self.addr,
            self.prefix,
            allowed.start(),
            allowed.end()
        )
    }
}

impl std::error::Error for ProxyNetworkError {}

/// The prefix lengths a network at `addr` can have. The first 96 bits of a
/// v4-mapped address are the same for every v4 address.
fn allowed_prefixes(addr: IpAddr) -> RangeInclusive<u8> {
    match addr {
        IpAddr::V4(_) => 0..=32,
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some() => 96..=128,
        IpAddr::V6(_) => 0..=128,
    }
}

/// Reduces a v4-mapped v6 address to the v4 address it denotes.
fn unmap(addr: IpAddr) -> IpAddr {
    match addr {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(addr, IpAddr::V4),
        IpAddr::V4(_) => addr,
    }
}

fn mask_v4(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

fn mask_v6(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    }
}

/// Configured trusted reverse proxies and the `X-Forwarded-*` headers they are
/// allowed to set.
///
/// Set them with
/// [`HostRouterConfig::trusted_proxies`](crate::HostRouterConfig::trusted_proxies).
/// [`Default::default`] trusts no peers and honors no headers, so PHP sees the
/// direct TCP peer address and connection scheme.
///
/// `X-Forwarded-For` is read from right to left, and the first address outside
/// the trusted networks is the client, or the leftmost where all are inside, as
/// with nginx's `real_ip_recursive on`.
/// List only headers the proxy sets on every request: one it passes through is
/// the client's own.
///
/// # Examples
///
/// ```
/// use std::net::IpAddr;
/// use ripht_host::{ForwardedHeader, ProxyNetwork, TrustedProxies};
///
/// let loopback = ProxyNetwork::new("127.0.0.1".parse::<IpAddr>()?, 32)?;
/// let proxies = TrustedProxies::new(
///     [loopback],
///     [
///         ForwardedHeader::For,
///         ForwardedHeader::Host,
///         ForwardedHeader::Proto,
///     ],
/// );
///
/// assert!(!proxies.is_empty());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, Default)]
pub struct TrustedProxies {
    networks: Vec<ProxyNetwork>,
    honored: BTreeSet<ForwardedHeader>,
}

impl TrustedProxies {
    /// Trusts `networks` to set exactly `honored`.
    ///
    /// Both halves are the caller's to state. Which headers a proxy product
    /// sets is deployment knowledge, and a header not named here is ignored
    /// even when present — because an unnamed header is not the proxy's word,
    /// it is whatever reached the proxy.
    #[must_use]
    pub fn new(
        networks: impl IntoIterator<Item = ProxyNetwork>,
        honored: impl IntoIterator<Item = ForwardedHeader>,
    ) -> Self {
        Self {
            networks: networks.into_iter().collect(),
            honored: honored.into_iter().collect(),
        }
    }

    /// Whether any peer is trusted at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.networks.is_empty() || self.honored.is_empty()
    }

    fn trusts(&self, peer: IpAddr) -> bool {
        self.networks.iter().any(|network| network.contains(peer))
    }

    fn honors(&self, header: ForwardedHeader) -> bool {
        self.honored.contains(&header)
    }

    /// Rewrites a request to reflect what a trusted proxy reports.
    ///
    /// A no-op unless the immediate peer is trusted, so an untrusted client
    /// sending these headers gets a response from the address it actually holds.
    ///
    /// # Errors
    ///
    /// When a trusted proxy sends a header this cannot parse. That is a
    /// misconfigured proxy rather than a hostile client — the peer already
    /// passed the trust gate — and responding to the request as though the header
    /// were absent would silently attribute it to the wrong client.
    pub(crate) fn project(
        &self,
        headers: &mut HeaderMap,
        connection: &mut Option<ConnectionMetadata>,
        authority: &mut Option<Authority>,
        target_scheme: &mut Option<Scheme>,
    ) -> Result<(), ForwardedHeaderError> {
        if self.is_empty() {
            return Ok(());
        }

        let Some(observed) = *connection else {
            return Ok(());
        };

        if !self.trusts(observed.remote_addr().ip()) {
            return Ok(());
        }

        let forwarded_for = if self.honors(ForwardedHeader::For) {
            self.client_of(headers)?
        } else {
            None
        };
        let forwarded_host = self
            .read(headers, ForwardedHeader::Host)?
            .map(forwarded_authority)
            .transpose()?;
        let forwarded_proto = self
            .read(headers, ForwardedHeader::Proto)?
            .map(|value| match single(value, ForwardedHeader::Proto)? {
                "http" => Ok(Scheme::HTTP),
                "https" => Ok(Scheme::HTTPS),
                _ => Err(ForwardedHeaderError::new(
                    "invalid x-forwarded-proto header",
                )),
            })
            .transpose()?;
        let forwarded_port = self
            .read(headers, ForwardedHeader::Port)?
            .map(|value| {
                port_number(single(value, ForwardedHeader::Port)?)
                    .ok_or_else(|| ForwardedHeaderError::new("invalid x-forwarded-port header"))
            })
            .transpose()?;

        let remote_addr = SocketAddr::new(
            forwarded_for.unwrap_or_else(|| observed.remote_addr().ip()),
            observed.remote_addr().port(),
        );
        let local_addr = SocketAddr::new(
            observed.local_addr().ip(),
            forwarded_port.unwrap_or_else(|| observed.local_addr().port()),
        );
        let tls = forwarded_proto
            .as_ref()
            .map_or(observed.is_tls(), |scheme| *scheme == Scheme::HTTPS);

        *connection = Some(ConnectionMetadata::new(remote_addr, local_addr, tls));

        if let Some(projected) = forwarded_host {
            set_authority(headers, authority, projected)?;
        }

        if let Some(port) = forwarded_port {
            let default_port = if tls { 443 } else { 80 };
            let port = (port != default_port).then_some(port);
            let projected = projected_authority_with_port(headers, authority, port)?;

            set_authority(headers, authority, projected)?;
        }

        // Gated on the authority, and that pairing is load-bearing rather than
        // incidental. For HTTP/1.x the worker's scheme check refuses a request
        // carrying an authority with no scheme, so writing one here without the
        // other would turn a proxied request into a mapping failure. Both are
        // absent together on an origin-form request, which is the common case
        // behind a proxy, and present together on an absolute-form one.
        //
        // PHP's own view of TLS does not come through here at all — it follows
        // the connection metadata set above, so `x-forwarded-proto` still
        // reaches the application as `HTTPS` on every request shape.
        if authority.is_some()
            && let Some(scheme) = forwarded_proto
        {
            *target_scheme = Some(scheme);
        }

        Ok(())
    }

    /// The nearest address in `x-forwarded-for` that no trusted network vouches
    /// for. Several field lines are one list, in the order they arrived.
    ///
    /// Walks right to left, discarding hops written by peers already trusted to
    /// speak, and stops at the first address that is not one of them — the
    /// client, as seen by the outermost proxy still under this host's control.
    ///
    /// The leftmost address where a trusted network vouches for all of them, and
    /// `None` without the header.
    fn client_of(&self, headers: &HeaderMap) -> Result<Option<IpAddr>, ForwardedHeaderError> {
        let invalid = || ForwardedHeaderError::new("invalid x-forwarded-for header");
        let mut client = None;

        for line in headers.get_all(ForwardedHeader::For.name()).iter().rev() {
            let line = line.to_str().map_err(|_| invalid())?;

            for hop in line.rsplit(',') {
                let hop = hop_address(hop.trim()).ok_or_else(invalid)?;

                client = Some(hop);
                if !self.trusts(hop) {
                    return Ok(client);
                }
            }
        }

        Ok(client)
    }

    fn read<'a>(
        &self,
        headers: &'a HeaderMap,
        header: ForwardedHeader,
    ) -> Result<Option<&'a str>, ForwardedHeaderError> {
        if !self.honors(header) {
            return Ok(None);
        }

        let name = header.name();
        let mut values = headers.get_all(name).into_iter();
        let Some(value) = values.next() else {
            return Ok(None);
        };

        // A repeated field line is the shape a pass-through proxy produces: the
        // client's line and the proxy's line both arrive, and picking either
        // one silently is picking whether to believe the client.
        if values.next().is_some() {
            return Err(ForwardedHeaderError::new(format!("repeated {name} header")));
        }
        let value = value
            .to_str()
            .map_err(|_| ForwardedHeaderError::new(format!("invalid {name} header")))?
            .trim();

        if value.is_empty() {
            return Err(ForwardedHeaderError::new(format!("empty {name} header")));
        }

        Ok(Some(value))
    }
}

/// The address of one hop, which some proxies write with its port or, for
/// IPv6, in brackets.
fn hop_address(hop: &str) -> Option<IpAddr> {
    if let Some(bracketed) = hop.strip_prefix('[').and_then(|hop| hop.strip_suffix(']')) {
        return bracketed.parse::<Ipv6Addr>().ok().map(IpAddr::V6);
    }

    hop.parse::<IpAddr>()
        .or_else(|_| hop.parse::<SocketAddr>().map(|hop| hop.ip()))
        .ok()
}

fn port_number(port: &str) -> Option<u16> {
    // `parse` takes a leading `+`.
    if !port.starts_with(|first: char| first.is_ascii_digit()) {
        return None;
    }

    port.parse().ok().map(NonZeroU16::get)
}

/// The single value of a header that carries exactly one.
///
/// Only `x-forwarded-for` is a list. The other three describe the client's own
/// leg, so a comma means some hop appended instead of overwriting and this host
/// cannot tell which entry is current.
fn single(value: &str, header: ForwardedHeader) -> Result<&str, ForwardedHeaderError> {
    if value.contains(',') {
        return Err(ForwardedHeaderError::new(format!(
            "{} header carries more than one value",
            header.name()
        )));
    }

    Ok(value)
}

/// Parses a forwarded authority, refusing anything but a host and port.
///
/// `Authority` accepts userinfo, and `host()` returns what follows the `@`
/// while `as_str()` keeps the whole string. Projecting that would put
/// `good.test@evil.test` in `HTTP_HOST` and `evil.test` in `SERVER_NAME` —
/// one header, two different hosts, and an application that validates the
/// first builds links to the second.
fn forwarded_authority(value: &str) -> Result<Authority, ForwardedHeaderError> {
    let invalid = || ForwardedHeaderError::new("invalid x-forwarded-host header");
    let authority = single(value, ForwardedHeader::Host)?
        .parse::<Authority>()
        .map_err(|_| invalid())?;

    if authority.as_str().contains('@') {
        return Err(ForwardedHeaderError::new(
            "x-forwarded-host header carries userinfo",
        ));
    }

    let (host, port) = authority.as_str().split_at(authority.host().len());
    let valid_host = if host.starts_with('[') {
        hop_address(host).is_some()
    } else {
        !host.is_empty()
    };
    let valid_port = port.is_empty() || port.strip_prefix(':').and_then(port_number).is_some();
    if !valid_host || !valid_port {
        return Err(invalid());
    }

    Ok(authority)
}

/// Rebuilds the authority with `port`, or without one, bracketing IPv6 hosts.
fn projected_authority_with_port(
    headers: &HeaderMap,
    authority: &Option<Authority>,
    port: Option<u16>,
) -> Result<Authority, ForwardedHeaderError> {
    let projected = if let Some(projected) = authority.as_ref() {
        projected.clone()
    } else {
        headers
            .get(HOST)
            .ok_or_else(|| {
                ForwardedHeaderError::new("x-forwarded-port requires an authority or host header")
            })?
            .to_str()
            .map_err(|_| ForwardedHeaderError::new("invalid host header"))?
            .parse::<Authority>()
            .map_err(|_| ForwardedHeaderError::new("invalid host header"))?
    };
    let host = projected.host();
    let mut authority = if host.starts_with('[') || !host.contains(':') {
        host.to_owned()
    } else {
        format!("[{host}]")
    };
    if let Some(port) = port {
        authority.push_str(&format!(":{port}"));
    }

    authority
        .parse::<Authority>()
        .map_err(|_| ForwardedHeaderError::new("invalid projected authority"))
}

fn set_authority(
    headers: &mut HeaderMap,
    authority: &mut Option<Authority>,
    projected: Authority,
) -> Result<(), ForwardedHeaderError> {
    let value = HeaderValue::from_str(projected.as_str())
        .map_err(|_| ForwardedHeaderError::new("invalid projected host header"))?;

    headers.insert(HOST, value);

    if authority.is_some() {
        *authority = Some(projected);
    }

    Ok(())
}

/// A trusted proxy sent a header that cannot be read.
#[derive(Debug)]
pub(crate) struct ForwardedHeaderError(String);

impl ForwardedHeaderError {
    fn new(detail: impl Into<String>) -> Self {
        Self(detail.into())
    }
}

impl std::fmt::Display for ForwardedHeaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ForwardedHeaderError {}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn loopback() -> ProxyNetwork {
        ProxyNetwork::new("127.0.0.1".parse().expect("addr"), 32).expect("network")
    }

    fn standard() -> TrustedProxies {
        TrustedProxies::new(
            [loopback()],
            [
                ForwardedHeader::For,
                ForwardedHeader::Host,
                ForwardedHeader::Proto,
            ],
        )
    }

    fn with_port() -> TrustedProxies {
        TrustedProxies::new(
            [loopback()],
            [
                ForwardedHeader::For,
                ForwardedHeader::Host,
                ForwardedHeader::Port,
                ForwardedHeader::Proto,
            ],
        )
    }

    fn peer() -> ConnectionMetadata {
        ConnectionMetadata::new(
            "127.0.0.1:51234".parse().expect("peer"),
            "127.0.0.1:8737".parse().expect("local"),
            false,
        )
    }

    /// A trusted proxy speaks for its client, past its own appended hop.
    #[test]
    fn a_trusted_proxy_speaks_for_its_client() {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("direct.test"));
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.10, 127.0.0.1"),
        );
        headers.insert(
            "x-forwarded-host",
            HeaderValue::from_static("forwarded.test:8443"),
        );
        let mut connection = Some(peer());
        let mut authority = None;
        let mut target_scheme = None;

        standard()
            .project(
                &mut headers,
                &mut connection,
                &mut authority,
                &mut target_scheme,
            )
            .expect("projection");

        let projected = connection.expect("connection");

        assert_eq!(projected.remote_addr().ip().to_string(), "203.0.113.10");
        assert_eq!(
            projected.remote_addr().port(),
            51234,
            "the port stays the one observed; the proxy reported only an address"
        );
        assert_eq!(headers[HOST], "forwarded.test:8443");
        assert!(authority.is_none());
        assert!(target_scheme.is_none());
    }

    /// Port and scheme reach the authority when both are honored.
    #[test]
    fn a_forwarded_port_and_scheme_reshape_the_authority() {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("direct.test"));
        headers.insert("x-forwarded-for", HeaderValue::from_static("203.0.113.10"));
        headers.insert(
            "x-forwarded-host",
            HeaderValue::from_static("forwarded.test"),
        );
        headers.insert("x-forwarded-port", HeaderValue::from_static("9443"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let mut connection = Some(peer());
        let mut authority = Some("direct.test".parse().expect("authority"));
        let mut target_scheme = Some(Scheme::HTTP);

        with_port()
            .project(
                &mut headers,
                &mut connection,
                &mut authority,
                &mut target_scheme,
            )
            .expect("projection");

        let projected = connection.expect("connection");

        assert_eq!(projected.remote_addr().ip().to_string(), "203.0.113.10");
        assert!(projected.is_tls());
        assert_eq!(
            projected.local_addr(),
            "127.0.0.1:9443".parse().expect("server address")
        );
        assert_eq!(headers[HOST], "forwarded.test:9443");
        assert_eq!(
            authority.expect("authority").as_str(),
            "forwarded.test:9443"
        );
        assert_eq!(target_scheme, Some(Scheme::HTTPS));
    }

    /// With no forwarded host, the port applies to the authority already known.
    #[test]
    fn a_forwarded_port_falls_back_to_the_target_authority() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-port", HeaderValue::from_static("9443"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let mut connection = Some(peer());
        let mut authority = Some("direct.test".parse().expect("authority"));
        let mut target_scheme = Some(Scheme::HTTP);

        with_port()
            .project(
                &mut headers,
                &mut connection,
                &mut authority,
                &mut target_scheme,
            )
            .expect("projection");

        assert!(connection.expect("connection").is_tls());
        assert_eq!(headers[HOST], "direct.test:9443");
        assert_eq!(authority.expect("authority").as_str(), "direct.test:9443");
        assert_eq!(target_scheme, Some(Scheme::HTTPS));
    }

    /// A browser leaves the scheme's default port out of `Host`.
    #[test]
    fn a_forwarded_default_port_is_left_out_of_the_host() {
        for (host, proto, port, projected_host) in [
            ("site.test", "https", 443, "site.test"),
            ("site.test:8080", "https", 443, "site.test"),
            ("[2001:db8::7]:8080", "https", 443, "[2001:db8::7]"),
            ("site.test:8080", "http", 80, "site.test"),
            ("site.test", "https", 80, "site.test:80"),
            ("site.test", "http", 443, "site.test:443"),
            ("[2001:db8::7]", "https", 8443, "[2001:db8::7]:8443"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("host", HeaderValue::from_static(host));
            headers.insert("x-forwarded-proto", HeaderValue::from_static(proto));
            headers.insert("x-forwarded-port", HeaderValue::from(port));
            let mut connection = Some(peer());

            with_port()
                .project(&mut headers, &mut connection, &mut None, &mut None)
                .expect("projection");

            assert_eq!(headers[HOST], projected_host, "{host} {proto} {port}");
            assert_eq!(connection.expect("connection").local_addr().port(), port);
        }
    }

    /// An untrusted peer's forwarded headers are never even parsed.
    ///
    /// The headers here are all malformed. A parser reached before the trust
    /// gate would reject the request; the gate means they are never read, so a
    /// direct client cannot make itself an error either.
    #[test]
    fn an_untrusted_peer_is_answered_from_the_address_it_holds() {
        let elsewhere = TrustedProxies::new(
            [ProxyNetwork::new("192.0.2.1".parse().expect("addr"), 32).expect("network")],
            [
                ForwardedHeader::For,
                ForwardedHeader::Host,
                ForwardedHeader::Port,
                ForwardedHeader::Proto,
            ],
        );
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("direct.test"));
        headers.insert("x-forwarded-for", HeaderValue::from_static("not-an-ip"));
        headers.insert("x-forwarded-port", HeaderValue::from_static("invalid"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("ftp"));
        let observed = peer();
        let mut connection = Some(observed);
        let mut authority = None;
        let mut target_scheme = None;

        elsewhere
            .project(
                &mut headers,
                &mut connection,
                &mut authority,
                &mut target_scheme,
            )
            .expect("an untrusted peer's headers are ignored, not rejected");

        assert_eq!(
            connection.expect("connection").remote_addr(),
            observed.remote_addr()
        );
        assert_eq!(headers[HOST], "direct.test");
        assert!(authority.is_none());
        assert!(target_scheme.is_none());
    }

    /// A header the proxy is not trusted to set is ignored even when present.
    ///
    /// This is the half the allowlist exists for: the peer is trusted, so the
    /// first gate passes, and `x-forwarded-port` still must not be believed —
    /// a proxy that does not set it did not overwrite whatever the client sent.
    #[test]
    fn a_header_outside_the_allowlist_is_not_believed() {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("direct.test"));
        headers.insert("x-forwarded-port", HeaderValue::from_static("9443"));
        let mut connection = Some(peer());
        let mut authority = Some("direct.test".parse().expect("authority"));
        let mut target_scheme = None;

        standard()
            .project(
                &mut headers,
                &mut connection,
                &mut authority,
                &mut target_scheme,
            )
            .expect("projection");

        assert_eq!(
            headers[HOST], "direct.test",
            "a port the proxy never sets is the client's word, not the proxy's"
        );
    }

    /// A trusted proxy sending something unparseable is a refusal, not a guess.
    #[test]
    fn a_trusted_proxy_sending_nonsense_is_refused() {
        for (name, value) in [
            ("x-forwarded-for", "not-an-ip"),
            ("x-forwarded-host", "not a host"),
            ("x-forwarded-host", "a.test:"),
            ("x-forwarded-host", "a.test:0"),
            ("x-forwarded-host", "a.test:+80"),
            ("x-forwarded-host", "[2001:db8::7]:99999"),
            ("x-forwarded-host", "[2001:db8::7]x"),
            ("x-forwarded-host", "[]"),
            ("x-forwarded-host", "[a.test]"),
            ("x-forwarded-host", ":80"),
            ("x-forwarded-port", "0"),
            ("x-forwarded-port", "+443"),
            ("x-forwarded-proto", "ftp"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("host", HeaderValue::from_static("direct.test"));
            headers.insert(
                axum::http::HeaderName::from_static(name),
                HeaderValue::from_str(value).expect("header value"),
            );
            let mut connection = Some(peer());
            let mut authority = None;
            let mut target_scheme = None;

            with_port()
                .project(
                    &mut headers,
                    &mut connection,
                    &mut authority,
                    &mut target_scheme,
                )
                .expect_err(value);
        }
    }

    #[test]
    fn a_forwarded_host_may_be_an_ipv6_address() {
        for host in ["[2001:db8::7]", "[2001:db8::7]:8443"] {
            assert_eq!(forwarded_authority(host).expect("authority"), host);
        }
    }

    /// A client's own hop, appended in front of the proxy's, is not believed.
    ///
    /// This is what an appending proxy produces — nginx's
    /// `$proxy_add_x_forwarded_for` joins the inbound value with `$remote_addr`
    /// — so `1.2.3.4` here is the attacker's claim and `203.0.113.10` is the
    /// address nginx actually observed.
    #[test]
    fn a_client_supplied_hop_in_front_of_the_proxys_is_not_believed() {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("direct.test"));
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 203.0.113.10, 127.0.0.1"),
        );
        let mut connection = Some(peer());
        let mut authority = None;
        let mut target_scheme = None;

        standard()
            .project(
                &mut headers,
                &mut connection,
                &mut authority,
                &mut target_scheme,
            )
            .expect("projection");

        assert_eq!(
            connection
                .expect("connection")
                .remote_addr()
                .ip()
                .to_string(),
            "203.0.113.10",
            "the nearest untrusted hop is the client; anything further left is \
             whatever that client chose to send"
        );
    }

    /// A client inside a trusted network is the farthest address, on whichever line.
    #[test]
    fn the_leftmost_of_only_trusted_addresses_is_the_client() {
        let network = ProxyNetwork::new([127, 0, 0, 0].into(), 8).expect("network");
        let proxies = TrustedProxies::new([network], [ForwardedHeader::For]);

        for lines in [
            &["127.0.0.3, 127.0.0.2"][..],
            &["127.0.0.3", "127.0.0.2"],
            &["127.0.0.3"],
        ] {
            let mut headers = HeaderMap::new();
            for line in lines {
                headers.append("x-forwarded-for", HeaderValue::from_static(line));
            }
            let mut connection = Some(peer());

            proxies
                .project(&mut headers, &mut connection, &mut None, &mut None)
                .expect("projection");

            assert_eq!(
                connection.expect("connection").remote_addr().ip(),
                IpAddr::from([127, 0, 0, 3]),
                "{lines:?}"
            );
        }
    }

    /// Userinfo would put one host in `HTTP_HOST` and another in `SERVER_NAME`.
    ///
    /// `Authority` accepts `good.test@evil.test`, reports `evil.test` from
    /// `host()`, and keeps the whole string in `as_str()`. An application that
    /// allowlists on the first and builds links from the second sends its users
    /// somewhere it never approved.
    #[test]
    fn a_forwarded_host_carrying_userinfo_is_refused() {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("direct.test"));
        headers.insert(
            "x-forwarded-host",
            HeaderValue::from_static("good.test@evil.test"),
        );
        let mut connection = Some(peer());
        let mut authority = None;
        let mut target_scheme = None;

        standard()
            .project(
                &mut headers,
                &mut connection,
                &mut authority,
                &mut target_scheme,
            )
            .expect_err("userinfo must be refused");

        assert_eq!(
            headers[HOST], "direct.test",
            "a refused projection leaves the request as it arrived"
        );
    }

    /// A proxy that adds its own line leaves the client's line above it.
    #[test]
    fn repeated_forwarded_for_lines_are_one_list() {
        for (lines, client) in [
            (["1.2.3.4", "203.0.113.10"], "203.0.113.10"),
            (["1.2.3.4, 203.0.113.10", "127.0.0.1"], "203.0.113.10"),
            (["1.2.3.4", "203.0.113.10:51320"], "203.0.113.10"),
            (["1.2.3.4", "[2001:db8::7]:51320"], "2001:db8::7"),
            (["1.2.3.4", "[2001:db8::7]"], "2001:db8::7"),
        ] {
            let mut headers = HeaderMap::new();
            for line in lines {
                headers.append("x-forwarded-for", HeaderValue::from_static(line));
            }
            let mut connection = Some(peer());

            standard()
                .project(&mut headers, &mut connection, &mut None, &mut None)
                .expect("a list over two lines");

            assert_eq!(
                connection.expect("connection").remote_addr().ip(),
                client.parse::<IpAddr>().expect("client address"),
                "{lines:?}"
            );
        }
    }

    /// A repeated field line means one of the two lines is the client's.
    #[test]
    fn a_repeated_forwarded_header_is_refused() {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("direct.test"));
        headers.append("x-forwarded-proto", HeaderValue::from_static("http"));
        headers.append("x-forwarded-proto", HeaderValue::from_static("https"));
        let mut connection = Some(peer());
        let mut authority = None;
        let mut target_scheme = None;

        standard()
            .project(
                &mut headers,
                &mut connection,
                &mut authority,
                &mut target_scheme,
            )
            .expect_err("a repeated forwarded header must be refused");
    }

    /// The single-value headers refuse a list rather than picking from it.
    ///
    /// Only `x-forwarded-for` accumulates. A comma in the other three means
    /// some hop appended where it should have overwritten, and no entry in the
    /// list is knowably current.
    #[test]
    fn a_list_in_a_single_value_header_is_refused() {
        for (name, value) in [
            ("x-forwarded-host", "a.test,b.test"),
            ("x-forwarded-proto", "https,http"),
            ("x-forwarded-port", "443,9443"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("host", HeaderValue::from_static("direct.test"));
            headers.insert(
                axum::http::HeaderName::from_static(name),
                HeaderValue::from_str(value).expect("header value"),
            );
            let mut connection = Some(peer());
            let mut authority = None;
            let mut target_scheme = None;

            with_port()
                .project(
                    &mut headers,
                    &mut connection,
                    &mut authority,
                    &mut target_scheme,
                )
                .expect_err("a list in a single-value header must be refused");
        }
    }

    #[test]
    fn a_v4_mapped_network_is_its_v4_network() {
        let mapped =
            |prefix| ProxyNetwork::new("::ffff:10.0.0.0".parse().expect("network address"), prefix);
        let network = mapped(104).expect("network");

        assert!(network.contains("10.200.0.1".parse().expect("member")));
        assert!(!network.contains("11.0.0.1".parse().expect("outsider")));
        assert_eq!(network.as_cidr(), "10.0.0.0/8");
        assert_eq!(
            mapped(95).expect_err("a wider network").to_string(),
            "::ffff:10.0.0.0/95: prefix length must be 96 to 128"
        );
    }

    /// A dual-stack listener reports v4 peers as v4-mapped; they still match.
    #[test]
    fn a_v4_mapped_peer_matches_its_v4_network() {
        assert!(
            loopback().contains("::ffff:127.0.0.1".parse().expect("addr")),
            "::ffff:127.0.0.1 is 127.0.0.1; a host on [::] must still trust it"
        );
        assert!(
            !loopback().contains("::1".parse().expect("addr")),
            "a native v6 loopback is a different address"
        );
    }

    /// Scheme and authority are written together or not at all.
    ///
    /// The worker refuses an HTTP/1.x request that carries an authority with
    /// no scheme, so projecting one without the other would turn a proxied
    /// request into a mapping failure. TLS still reaches PHP either way — it
    /// travels on the connection, not the authority.
    #[test]
    fn a_projected_scheme_never_outlives_its_authority() {
        for authority in [
            None,
            Some("origin.test".parse::<Authority>().expect("authority")),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("host", HeaderValue::from_static("direct.test"));
            headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
            let mut connection = Some(peer());
            let mut authority = authority;
            let mut target_scheme = None;

            standard()
                .project(
                    &mut headers,
                    &mut connection,
                    &mut authority,
                    &mut target_scheme,
                )
                .expect("projection");

            assert_eq!(
                authority.is_some(),
                target_scheme.is_some(),
                "an authority without a scheme is refused downstream"
            );
            assert!(
                connection.expect("connection").is_tls(),
                "the forwarded scheme reaches PHP on the connection regardless"
            );
        }
    }

    /// Trust needs both a network and a header it may set.
    #[test]
    fn trust_needs_a_network_and_a_header() {
        assert!(!standard().is_empty());
        assert!(TrustedProxies::default().is_empty());
        assert!(TrustedProxies::new([loopback()], []).is_empty());
        assert!(TrustedProxies::new([], [ForwardedHeader::For]).is_empty());
    }

    /// A prefix wider than its address family is refused rather than masked.
    #[test]
    fn a_prefix_wider_than_its_address_is_refused() {
        assert!(ProxyNetwork::new("127.0.0.1".parse().expect("addr"), 33).is_err());
        assert!(ProxyNetwork::new("::1".parse().expect("addr"), 129).is_err());
        assert!(ProxyNetwork::new("::1".parse().expect("addr"), 128).is_ok());
    }

    /// A v4 proxy does not vouch for a v6 peer.
    #[test]
    fn networks_do_not_match_across_address_families() {
        assert!(!loopback().contains("::1".parse().expect("addr")));
    }
}
