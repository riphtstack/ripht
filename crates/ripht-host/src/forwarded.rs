//! Projecting a request through a trusted reverse proxy.
//!
//! A host behind nginx, Caddy, or a load balancer sees the proxy's address on
//! every connection, and the client's real address only in headers the proxy
//! added. Those headers are unauthenticated — a client can send them too — so
//! honoring them is a decision about *who is speaking*, not about parsing.
//!
//! Two gates, in this order:
//!
//! 1. **The immediate peer must be a configured proxy.** Headers from anyone
//!    else are ignored entirely, so a direct client cannot claim another
//!    address by asking.
//! 2. **Only the named headers are honored.** A proxy that sets three headers
//!    should not have a fourth believed on its behalf, because the fourth is
//!    whatever the client sent.
//!
//! Nothing here decides which headers a given proxy product sets. That is the
//! deploying host's knowledge, and encoding it as a list of product names would
//! mean tracking their behavior forever.
//!
//! # What the second gate does not do
//!
//! Naming a header says the deployment *intends* the proxy to own it. It cannot
//! check that the proxy actually sets it. An nginx with no `proxy_set_header
//! X-Forwarded-For` passes the client's own header through untouched, and this
//! module honors it — the value is the client's, but it arrived from a trusted
//! peer and is indistinguishable from the proxy's word.
//!
//! So the guarantee is: **a header this module honors must be one the proxy
//! overwrites unconditionally.** A header the proxy merely forwards is client
//! input wearing the proxy's address. Only the deploying host can tell the two
//! apart, which is why the list is configuration and not a product name.
//!
//! # Why the address list is read from the right
//!
//! `x-forwarded-for` accumulates left to right, oldest hop first, and the
//! common proxy configurations *append* rather than replace — nginx's
//! `$proxy_add_x_forwarded_for` joins the inbound value with `$remote_addr`.
//! A client that sends its own `x-forwarded-for` therefore lands leftmost, in
//! front of every address the infrastructure added.
//!
//! Reading the leftmost entry hands that client its own `REMOTE_ADDR`. This
//! module instead walks from the right, discarding hops that are themselves
//! trusted networks, and takes the first address that is not — the same rule as
//! nginx's `real_ip_recursive` and RFC 7239. The rightmost entry was written by
//! the nearest proxy and cannot be forged by the client; each one discarded
//! after it was written by a peer already trusted to speak.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};

use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::header::HOST;
use axum::http::uri::{Authority, Scheme};

use crate::{ConnectionMetadata, RuntimeError};

/// A forwarded header a trusted proxy is permitted to set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ForwardedHeader {
    /// `x-forwarded-for` — the client address the proxy observed.
    For,
    /// `x-forwarded-host` — the authority the client asked for.
    Host,
    /// `x-forwarded-proto` — whether the client's leg was TLS.
    Proto,
    /// `x-forwarded-port` — the port the client connected to.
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
    /// # Errors
    ///
    /// When the prefix is longer than the address family allows, which would
    /// otherwise produce a network matching nothing or everything depending on
    /// how the mask overflowed.
    pub fn new(addr: IpAddr, prefix: u8) -> Result<Self, ProxyNetworkError> {
        let width = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };

        if prefix > width {
            return Err(ProxyNetworkError {
                addr,
                prefix,
                width,
            });
        }

        Ok(Self { addr, prefix })
    }

    /// Whether `ip` falls inside this network.
    ///
    /// Mixed families never match: a v4 proxy does not vouch for a v6 peer.
    /// A v4-mapped v6 address is not a mixed family — `::ffff:127.0.0.1` *is*
    /// `127.0.0.1`, and a dual-stack listener reports every v4 peer that way —
    /// so both sides are unmapped before comparing. Without that, a host
    /// listening on `[::]` silently trusts nobody and attributes every request
    /// to its own proxy.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (unmap(self.addr), unmap(ip)) {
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

    /// The network in CIDR notation, as it was configured.
    ///
    /// Echoes the address it was built from rather than the network base, so
    /// `10.1.2.3/8` renders as written. That makes it a faithful diagnostic —
    /// an operator sees the entry they typed — but it is not a normal form,
    /// and two networks that match identically can render differently.
    #[must_use]
    pub fn as_cidr(&self) -> String {
        format!("{}/{}", self.addr, self.prefix)
    }
}

/// A prefix length the address family cannot represent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProxyNetworkError {
    addr: IpAddr,
    prefix: u8,
    width: u8,
}

impl ProxyNetworkError {
    /// The address whose prefix was refused, so a caller can name the entry.
    #[must_use]
    pub const fn addr(&self) -> IpAddr {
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
        write!(
            f,
            "{}/{} exceeds the {}-bit address it applies to",
            self.addr, self.prefix, self.width
        )
    }
}

impl std::error::Error for ProxyNetworkError {}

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

/// Which peers may speak for their clients, and what they may say.
///
/// Empty networks means no peer is trusted, which is the safe default: a host
/// that has not said who its proxies are gets the address it observed.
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
    /// sending these headers is answered from the address it actually holds.
    ///
    /// # Errors
    ///
    /// When a trusted proxy sends a header this cannot parse. That is a
    /// misconfigured proxy rather than a hostile client — the peer already
    /// passed the trust gate — and answering the request as though the header
    /// were absent would silently attribute it to the wrong client.
    pub fn project(
        &self,
        headers: &mut HeaderMap,
        connection: &mut Option<ConnectionMetadata>,
        authority: &mut Option<Authority>,
        target_scheme: &mut Option<Scheme>,
    ) -> Result<(), RuntimeError> {
        if self.is_empty() {
            return Ok(());
        }

        let Some(observed) = *connection else {
            return Ok(());
        };

        if !self.trusts(observed.remote_addr().ip()) {
            return Ok(());
        }

        let forwarded_for = self
            .read(headers, ForwardedHeader::For)?
            .map(|value| self.client_of(value))
            .transpose()?
            .flatten();
        let forwarded_host = self
            .read(headers, ForwardedHeader::Host)?
            .map(forwarded_authority)
            .transpose()?;
        let forwarded_proto = self
            .read(headers, ForwardedHeader::Proto)?
            .map(|value| match single(value, ForwardedHeader::Proto)? {
                "http" => Ok(Scheme::HTTP),
                "https" => Ok(Scheme::HTTPS),
                _ => Err(projection_error("invalid x-forwarded-proto header")),
            })
            .transpose()?;
        let forwarded_port = self
            .read(headers, ForwardedHeader::Port)?
            .map(|value| {
                single(value, ForwardedHeader::Port)?
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0)
                    .ok_or_else(|| projection_error("invalid x-forwarded-port header"))
            })
            .transpose()?;

        let remote_addr = SocketAddr::new(
            forwarded_for.unwrap_or_else(|| observed.remote_addr().ip()),
            observed.remote_addr().port(),
        );
        let tls = forwarded_proto
            .as_ref()
            .map_or(observed.tls(), |scheme| *scheme == Scheme::HTTPS);

        *connection = Some(ConnectionMetadata::new(
            remote_addr,
            observed.local_addr(),
            tls,
        ));

        if let Some(projected) = forwarded_host {
            set_authority(headers, authority, projected)?;
        }

        if let Some(port) = forwarded_port {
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

    /// The nearest address in `value` that no trusted network vouches for.
    ///
    /// Walks right to left, discarding hops written by peers already trusted to
    /// speak, and stops at the first address that is not one of them — the
    /// client, as seen by the outermost proxy still under this host's control.
    ///
    /// `None` when every hop is a trusted proxy, which means the request never
    /// carried a client address distinct from the infrastructure's own. The
    /// observed peer stands in that case.
    fn client_of(&self, value: &str) -> Result<Option<IpAddr>, RuntimeError> {
        let mut client = None;

        for hop in value.rsplit(',') {
            let hop = hop
                .trim()
                .parse::<IpAddr>()
                .map_err(|_| projection_error("invalid x-forwarded-for header"))?;

            if !self.trusts(hop) {
                client = Some(hop);
                break;
            }
        }

        Ok(client)
    }

    fn read<'a>(
        &self,
        headers: &'a HeaderMap,
        header: ForwardedHeader,
    ) -> Result<Option<&'a str>, RuntimeError> {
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
            return Err(projection_error(format!("repeated {name} header")));
        }
        let value = value
            .to_str()
            .map_err(|_| projection_error(format!("invalid {name} header")))?
            .trim();

        if value.is_empty() {
            return Err(projection_error(format!("empty {name} header")));
        }

        Ok(Some(value))
    }
}

/// The single value of a header that carries exactly one.
///
/// Only `x-forwarded-for` is a list. The other three describe the client's own
/// leg, so a comma means some hop appended instead of overwriting and this host
/// cannot tell which entry is current.
fn single(value: &str, header: ForwardedHeader) -> Result<&str, RuntimeError> {
    if value.contains(',') {
        return Err(projection_error(format!(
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
fn forwarded_authority(value: &str) -> Result<Authority, RuntimeError> {
    let authority = single(value, ForwardedHeader::Host)?
        .parse::<Authority>()
        .map_err(|_| projection_error("invalid x-forwarded-host header"))?;

    if authority.as_str().contains('@') {
        return Err(projection_error("x-forwarded-host header carries userinfo"));
    }

    Ok(authority)
}

/// Rebuilds the authority around a forwarded port, bracketing IPv6 hosts.
fn projected_authority_with_port(
    headers: &HeaderMap,
    authority: &Option<Authority>,
    port: u16,
) -> Result<Authority, RuntimeError> {
    let projected = if let Some(projected) = authority.as_ref() {
        projected.clone()
    } else {
        headers
            .get(HOST)
            .ok_or_else(|| {
                projection_error("x-forwarded-port requires an authority or host header")
            })?
            .to_str()
            .map_err(|_| projection_error("invalid host header"))?
            .parse::<Authority>()
            .map_err(|_| projection_error("invalid host header"))?
    };
    let host = projected.host();
    let host_and_port = if host.starts_with('[') || !host.contains(':') {
        format!("{host}:{port}")
    } else {
        format!("[{host}]:{port}")
    };

    host_and_port
        .parse::<Authority>()
        .map_err(|_| projection_error("invalid projected authority"))
}

fn set_authority(
    headers: &mut HeaderMap,
    authority: &mut Option<Authority>,
    projected: Authority,
) -> Result<(), RuntimeError> {
    let value = HeaderValue::from_str(projected.as_str())
        .map_err(|_| projection_error("invalid projected host header"))?;

    headers.insert(HOST, value);

    if authority.is_some() {
        *authority = Some(projected);
    }

    Ok(())
}

/// A trusted proxy sent something unparseable.
///
/// Reported as invalid data rather than as a client fault: the peer passed the
/// trust gate, so this is the deployment disagreeing with itself.
fn projection_error(detail: impl Into<String>) -> RuntimeError {
    RuntimeError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        detail.into(),
    ))
}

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
        assert!(projected.tls());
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

        assert!(connection.expect("connection").tls());
        assert_eq!(headers[HOST], "direct.test:9443");
        assert_eq!(authority.expect("authority").as_str(), "direct.test:9443");
        assert_eq!(target_scheme, Some(Scheme::HTTPS));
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
            ("x-forwarded-port", "0"),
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

            let failure = with_port()
                .project(
                    &mut headers,
                    &mut connection,
                    &mut authority,
                    &mut target_scheme,
                )
                .expect_err("a trusted malformed header must be refused");

            assert!(matches!(failure, RuntimeError::Io(_)), "{name}: {failure}");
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

    /// Every hop being a trusted proxy leaves the observed peer in place.
    #[test]
    fn an_all_proxy_chain_yields_no_client_address() {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("direct.test"));
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("127.0.0.1, 127.0.0.1"),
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
            "127.0.0.1",
            "no hop identifies a client, so the observed peer stands"
        );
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

        let failure = standard()
            .project(
                &mut headers,
                &mut connection,
                &mut authority,
                &mut target_scheme,
            )
            .expect_err("userinfo must be refused");

        assert!(matches!(failure, RuntimeError::Io(_)), "{failure}");
        assert_eq!(
            headers[HOST], "direct.test",
            "a refused projection leaves the request as it arrived"
        );
    }

    /// A repeated field line means one of the two lines is the client's.
    #[test]
    fn a_repeated_forwarded_header_is_refused() {
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("direct.test"));
        headers.append("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        headers.append("x-forwarded-for", HeaderValue::from_static("203.0.113.10"));
        let mut connection = Some(peer());
        let mut authority = None;
        let mut target_scheme = None;

        let failure = standard()
            .project(
                &mut headers,
                &mut connection,
                &mut authority,
                &mut target_scheme,
            )
            .expect_err("a repeated forwarded header must be refused");

        assert!(matches!(failure, RuntimeError::Io(_)), "{failure}");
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

            let failure = with_port()
                .project(
                    &mut headers,
                    &mut connection,
                    &mut authority,
                    &mut target_scheme,
                )
                .expect_err("a list in a single-value header must be refused");

            assert!(matches!(failure, RuntimeError::Io(_)), "{name}: {failure}");
        }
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
                connection.expect("connection").tls(),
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
