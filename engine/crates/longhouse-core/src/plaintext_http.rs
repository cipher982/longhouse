//! The plaintext-http rule for Runtime Host addresses.
//!
//! Native clients send the device token and every transcript to the address
//! they are pointed at. https is always fine. Plaintext http is fine to
//! loopback and to Tailscale addresses (WireGuard encrypts that transport),
//! refused to a LAN or private address unless the user opted in, and refused
//! everywhere else.
//!
//! One rule, three clients: this module, `server/zerg/services/plaintext_http.py`
//! and `ios/Sources/Shared/Auth/PlaintextHTTP.swift`. The macOS app makes no
//! requests of its own. `schemas/plaintext-http-vectors.json` is the shared
//! case list all three read in their tests; change the rule there first.
//!
//! The rule classifies names by their suffix: `*.ts.net` (MagicDNS) counts as
//! Tailscale and `*.local` as LAN. A Tailscale class is only half the story:
//! a 100.x address or a `.ts.net` name says nothing about whether Tailscale is
//! running. `tailscale_route_problem` is the other half, checked before the
//! token is sent: the machine has a Tailscale interface up, and a name resolves
//! only to Tailscale addresses. Without that, plain http to a Tailscale
//! destination is refused like any other. The `tailscale_names` vectors pin
//! the name half; the Python and Swift checks apply it too (a name that
//! resolves outside the tailnet is treated as LAN).
//!
//! Self-contained on purpose: both the `longhouse` facade and the engine
//! include this file.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::path::Path;
use std::str::FromStr;

use anyhow::{bail, Result};

pub const OPT_IN_ENV: &str = "LONGHOUSE_ALLOW_INSECURE_HTTP";
pub const OPT_IN_FLAG: &str = "--allow-insecure-http";
/// The machine-state field that keeps the opt-in beside the address it covers.
pub const STATE_FIELD: &str = "allow_insecure_http";

const TAILSCALE_SUFFIX: &str = ".ts.net";
const LOCAL_SUFFIX: &str = ".local";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostClass {
    Loopback,
    Tailscale,
    Lan,
    Public,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Allowed,
    AllowedWarn,
    RefusedLan,
    RefusedPublic,
    Invalid,
}

impl Outcome {
    pub fn usable(self) -> bool {
        matches!(self, Outcome::Allowed | Outcome::AllowedWarn)
    }
}

/// Only canonical dotted-quad IPv4 (no leading zeros) is an address here; a
/// URL parser may read other spellings differently, so they stay names.
fn parse_ipv4(host: &str) -> Option<Ipv4Addr> {
    let mut octets = [0u8; 4];
    let mut parts = host.split('.');
    for octet in &mut octets {
        let part = parts.next()?;
        if !part.bytes().all(|byte| byte.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        *octet = part.parse().ok()?;
    }
    parts.next().is_none().then(|| Ipv4Addr::from(octets))
}

pub fn classify_ipv4(address: Ipv4Addr) -> HostClass {
    let [a, b, _, _] = address.octets();
    if a == 127 {
        HostClass::Loopback
    } else if a == 100 && (b & 0xc0) == 64 {
        HostClass::Tailscale
    } else if a == 10
        || (a == 172 && (b & 0xf0) == 16)
        || (a == 192 && b == 168)
        || (a == 169 && b == 254)
    {
        HostClass::Lan
    } else {
        HostClass::Public
    }
}

pub fn classify_ipv6(address: Ipv6Addr) -> HostClass {
    let segments = address.segments();
    if address == Ipv6Addr::LOCALHOST {
        HostClass::Loopback
    } else if segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0 {
        HostClass::Tailscale
    } else if (segments[0] & 0xffc0) == 0xfe80 || (segments[0] & 0xfe00) == 0xfc00 {
        HostClass::Lan
    } else {
        // IPv4-mapped addresses land here on purpose: they are not judged by
        // the IPv4 they wrap.
        HostClass::Public
    }
}

/// Classify a URL host: case-folded, one trailing dot removed.
pub fn classify_host(host: &str) -> HostClass {
    let host = host.trim().to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host == "localhost" {
        return HostClass::Loopback;
    }
    if host.contains(':') {
        return match (!host.contains('%'))
            .then(|| Ipv6Addr::from_str(host).ok())
            .flatten()
        {
            Some(address) => classify_ipv6(address),
            None => HostClass::Public,
        };
    }
    if let Some(address) = parse_ipv4(host) {
        return classify_ipv4(address);
    }
    // Empty strings and leading/trailing/consecutive dots (including bare
    // ".ts.net" and ".local") produce an empty label here and fall to Public.
    if host.split('.').any(str::is_empty) {
        return HostClass::Public;
    }
    if host.ends_with(TAILSCALE_SUFFIX) {
        HostClass::Tailscale
    } else if host.ends_with(LOCAL_SUFFIX) {
        HostClass::Lan
    } else {
        HostClass::Public
    }
}

/// Judge a Runtime Host address under the plaintext-http rule.
///
/// The host is the one the URL parser (the same one `reqwest` dials with)
/// extracts, so the judged address is the dialed one.
pub fn check(url: &str, allow_insecure_http: bool) -> Outcome {
    let text = url.trim();
    let Ok(parsed) = url::Url::parse(text) else {
        return Outcome::Invalid;
    };
    let Some(host) = parsed.host_str() else {
        return Outcome::Invalid;
    };
    match parsed.scheme() {
        "https" => return Outcome::Allowed,
        "http" => {}
        _ => return Outcome::Invalid,
    }
    // A backslash is a path separator to some URL parsers and userinfo to
    // others, so two components could disagree about which host this is.
    if text.contains('\\') {
        return Outcome::Invalid;
    }
    match classify_host(host.trim_start_matches('[').trim_end_matches(']')) {
        HostClass::Loopback | HostClass::Tailscale => Outcome::Allowed,
        HostClass::Lan if allow_insecure_http => Outcome::AllowedWarn,
        HostClass::Lan => Outcome::RefusedLan,
        HostClass::Public => Outcome::RefusedPublic,
    }
}

/// The error a refused address gets; a LAN refusal names the opt-in.
pub fn refusal_message(url: &str, outcome: Outcome) -> String {
    let url = url.trim();
    match outcome {
        Outcome::RefusedLan => format!(
            "Refusing plaintext {url}: http:// to a LAN address sends the device token and every \
             transcript unencrypted. If you trust this network, opt in with {OPT_IN_FLAG} (or \
             {OPT_IN_ENV}=1). Otherwise use https://, or reach the box over Tailscale, where \
             http:// is allowed (a 100.x address or a .ts.net name)."
        ),
        Outcome::RefusedPublic => format!(
            "Refusing plaintext {url}: http:// is allowed only to loopback and Tailscale addresses \
             (100.64.0.0/10, fd7a:115c:a1e0::/48, *.ts.net). Use https:// (Caddy, nginx, or \
             `tailscale serve`)."
        ),
        _ => format!("{url:?} is not an http(s) Longhouse address."),
    }
}

/// The one-line warning printed each time an opted-in LAN address is used.
pub fn insecure_warning(url: &str) -> String {
    format!(
        "WARNING: {} is plain http, allowed by {OPT_IN_FLAG}: the device token and every \
         transcript cross this network unencrypted.",
        url.trim()
    )
}

/// Refuse an address the rule forbids, and print the warning for an opted-in
/// LAN one. Returns the outcome so a caller can tell whether the opt-in was
/// the thing that allowed it.
pub fn enforce(url: &str, allow_insecure_http: bool) -> Result<Outcome> {
    let outcome = check(url, allow_insecure_http);
    match outcome {
        Outcome::Allowed => {}
        Outcome::AllowedWarn => eprintln!("{}", insecure_warning(url)),
        _ => bail!("{}", refusal_message(url, outcome)),
    }
    Ok(outcome)
}

/// `enforce` for a process that reads its opt-in from `machine_dir`: the
/// environment, or the one stored with exactly this address. A Tailscale
/// address also needs Tailscale to be up (`require_tailscale_route`).
pub fn enforce_for_machine(machine_dir: &Path, url: &str) -> Result<Outcome> {
    let outcome = enforce(url, opt_in_enabled(machine_dir, url))?;
    require_tailscale_route(url)?;
    Ok(outcome)
}

/// One address on a local network interface, with the interface flags the
/// Tailscale check reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterfaceAddr {
    pub addr: IpAddr,
    pub up: bool,
    pub point_to_point: bool,
}

/// What the Tailscale route check reads from this machine; tests pass a fake.
pub trait LocalNetwork {
    fn interface_addrs(&self) -> Vec<InterfaceAddr>;
    fn resolve(&self, host: &str) -> std::io::Result<Vec<IpAddr>>;
}

/// The real interfaces (`getifaddrs`) and the system resolver.
pub struct SystemNetwork;

impl LocalNetwork for SystemNetwork {
    fn interface_addrs(&self) -> Vec<InterfaceAddr> {
        system_interface_addrs()
    }

    fn resolve(&self, host: &str) -> std::io::Result<Vec<IpAddr>> {
        Ok((host, 0)
            .to_socket_addrs()?
            .map(|address| address.ip())
            .collect())
    }
}

#[cfg(unix)]
fn interface_addr_from_flags(addr: IpAddr, flags: libc::c_int) -> InterfaceAddr {
    InterfaceAddr {
        addr,
        up: flags & libc::IFF_UP != 0,
        point_to_point: flags & libc::IFF_POINTOPOINT != 0,
    }
}

#[cfg(unix)]
unsafe fn ip_addr_from_sockaddr(sa: *const libc::sockaddr) -> Option<IpAddr> {
    if sa.is_null() {
        return None;
    }
    match i32::from((*sa).sa_family) {
        libc::AF_INET => {
            let sin = &*(sa as *const libc::sockaddr_in);
            Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(
                sin.sin_addr.s_addr,
            ))))
        }
        libc::AF_INET6 => {
            let sin6 = &*(sa as *const libc::sockaddr_in6);
            Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr)))
        }
        _ => None,
    }
}

#[cfg(unix)]
fn system_interface_addrs() -> Vec<InterfaceAddr> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list this function frees below.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = head;
    while !cursor.is_null() {
        // SAFETY: `cursor` is a node of the list getifaddrs returned.
        let entry = unsafe { &*cursor };
        cursor = entry.ifa_next;
        // SAFETY: a non-null ifa_addr points at a sockaddr whose family says
        // which sockaddr_* it is.
        let Some(addr) = (unsafe { ip_addr_from_sockaddr(entry.ifa_addr) }) else {
            continue;
        };
        let flags = entry.ifa_flags as libc::c_int;
        out.push(interface_addr_from_flags(addr, flags));
    }
    // SAFETY: `head` came from a successful getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(head) };
    out
}

#[cfg(not(unix))]
fn system_interface_addrs() -> Vec<InterfaceAddr> {
    Vec::new()
}

fn is_tailscale_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => classify_ipv4(address) == HostClass::Tailscale,
        IpAddr::V6(address) => classify_ipv6(address) == HostClass::Tailscale,
    }
}

/// Whether Tailscale is up here: an interface that is up and point-to-point
/// (a tunnel, which is what Tailscale creates) holds a Tailscale address. An
/// ordinary network that hands out 100.64.0.0/10 addresses (carrier-grade
/// NAT) does not count.
pub fn tailscale_interface_up(interfaces: &[InterfaceAddr]) -> bool {
    interfaces
        .iter()
        .any(|entry| entry.up && entry.point_to_point && is_tailscale_ip(entry.addr))
}

/// The host of `url` when it is plain http to a Tailscale destination: the
/// only addresses whose safety depends on Tailscale being up.
fn plain_tailscale_host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    (classify_host(&host) == HostClass::Tailscale).then_some(host)
}

/// Whether `url` needs `tailscale_route_problem` at all; a cheap check that
/// keeps https and loopback clients off the blocking route check.
#[allow(dead_code)] // The engine's long-lived clients; the CLI facade checks once.
pub fn needs_tailscale_route(url: &str) -> bool {
    plain_tailscale_host(url).is_some()
}

/// Why plain http to `url` cannot be trusted to travel over Tailscale right
/// now, or `None` when it can, or when `url` is not plain http to a Tailscale
/// destination (https, loopback and LAN are judged by `check` alone).
///
/// The rule allows plain http to Tailscale because WireGuard encrypts it, and
/// that holds only when the packets actually go through Tailscale. So this
/// asks for evidence: a Tailscale interface is up on this machine, and a name
/// resolves only to Tailscale addresses. The interface is checked first, so a
/// name is never looked up on a network Tailscale is not covering.
pub fn tailscale_route_problem(url: &str, network: &dyn LocalNetwork) -> Option<String> {
    let host = plain_tailscale_host(url)?;
    if !tailscale_interface_up(&network.interface_addrs()) {
        return Some(format!(
            "Not connecting to {host} over plain http: Tailscale does not look connected on \
             this machine (no Tailscale interface is up), so the device token would cross \
             the local network unencrypted. Connect Tailscale, or use https://."
        ));
    }
    if parse_ipv4(&host).is_some() || Ipv6Addr::from_str(&host).is_ok() {
        return None;
    }
    let addresses = match network.resolve(&host) {
        Ok(addresses) if !addresses.is_empty() => addresses,
        Ok(_) => {
            return Some(format!(
                "Not connecting to {host} over plain http: the name resolved to no address."
            ))
        }
        Err(error) => {
            return Some(format!(
                "Not connecting to {host} over plain http: resolving the name failed ({error})."
            ))
        }
    };
    if let Some(outside) = addresses.iter().find(|address| !is_tailscale_ip(**address)) {
        return Some(format!(
            "Not connecting to {host} over plain http: the name resolved to {outside}, which \
             is not a Tailscale address, so the device token would leave the tailnet \
             unencrypted. Check that MagicDNS is on, use the 100.x address, or use https://."
        ));
    }
    None
}

/// `tailscale_route_problem` against this machine, as an error.
pub fn require_tailscale_route(url: &str) -> Result<()> {
    match tailscale_route_problem(url, &SystemNetwork) {
        Some(problem) => bail!("{problem}"),
        None => Ok(()),
    }
}

pub fn env_opt_in() -> bool {
    std::env::var(OPT_IN_ENV)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// An address compared the way every client compares it: scheme and host are
/// case-insensitive.
fn address_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// The opt-in stored in `<machine_dir>/state.json` beside the runtime URL,
/// for exactly that address: a different address is a new decision.
pub fn stored_opt_in_for(machine_dir: &Path, url: &str) -> bool {
    let Some(state) = std::fs::read(machine_dir.join("state.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
    else {
        return false;
    };
    let same_address = state
        .get("runtime_url")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|stored| address_key(stored) == address_key(url));
    same_address
        && state
            .get(STATE_FIELD)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
}

/// Whether this process may use the LAN address `url` over plain http: the
/// environment, or what `longhouse auth` stored with that same address.
pub fn opt_in_enabled(machine_dir: &Path, url: &str) -> bool {
    env_opt_in() || stored_opt_in_for(machine_dir, url)
}

/// The scheme of `url` lowercased, and the rest after `://`, when it is an
/// http(s) address. A scheme is case-insensitive, and the shared rule judges
/// `HTTP://...` like `http://...`.
pub fn split_http_scheme(url: &str) -> Option<(&'static str, &str)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    match scheme.to_ascii_lowercase().as_str() {
        "http" => Some(("http", rest)),
        "https" => Some(("https", rest)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTORS: &str = include_str!("../../../../schemas/plaintext-http-vectors.json");

    fn vectors() -> serde_json::Value {
        serde_json::from_str(VECTORS).expect("vectors are valid JSON")
    }

    fn class_name(class: HostClass) -> &'static str {
        match class {
            HostClass::Loopback => "loopback",
            HostClass::Tailscale => "tailscale",
            HostClass::Lan => "lan",
            HostClass::Public => "public",
        }
    }

    fn outcome_name(outcome: Outcome) -> &'static str {
        match outcome {
            Outcome::Allowed => "allowed",
            Outcome::AllowedWarn => "allowed_warn",
            Outcome::RefusedLan => "refused_lan",
            Outcome::RefusedPublic => "refused_public",
            Outcome::Invalid => "invalid",
        }
    }

    #[test]
    fn host_classification_matches_the_shared_vectors() {
        let vectors = vectors();
        let cases = vectors["hosts"].as_array().unwrap();
        assert!(cases.len() > 40, "the vectors were not read");
        for case in cases {
            let host = case["host"].as_str().unwrap();
            assert_eq!(
                class_name(classify_host(host)),
                case["class"].as_str().unwrap(),
                "host {host:?}"
            );
        }
    }

    #[test]
    fn url_verdicts_match_the_shared_vectors() {
        let vectors = vectors();
        let cases = vectors["urls"].as_array().unwrap();
        assert!(cases.len() > 40, "the vectors were not read");
        for case in cases {
            let url = case["url"].as_str().unwrap();
            let allow = case["allow_insecure_http"].as_bool().unwrap();
            assert_eq!(
                outcome_name(check(url, allow)),
                case["verdict"].as_str().unwrap(),
                "url {url:?} allow_insecure_http={allow}"
            );
        }
    }

    #[test]
    fn the_tailscale_v4_edges_are_exact() {
        assert_eq!(classify_host("100.63.255.255"), HostClass::Public);
        assert_eq!(classify_host("100.64.0.1"), HostClass::Tailscale);
        assert_eq!(classify_host("100.127.255.255"), HostClass::Tailscale);
        assert_eq!(classify_host("100.128.0.0"), HostClass::Public);
    }

    #[test]
    fn a_lan_refusal_names_the_opt_in_and_a_public_one_does_not() {
        let lan = refusal_message("http://192.168.1.20:8080", Outcome::RefusedLan);
        assert!(lan.contains(OPT_IN_FLAG) && lan.contains(OPT_IN_ENV) && lan.contains("Tailscale"));
        let public = refusal_message("http://demo.longhouse.ai", Outcome::RefusedPublic);
        assert!(!public.contains(OPT_IN_FLAG) && public.contains("https://"));
    }

    #[test]
    fn the_warning_is_one_line_naming_the_address_and_the_opt_in() {
        let warning = insecure_warning(" http://192.168.1.20:8080 ");
        assert!(!warning.contains('\n'));
        assert!(warning.contains("http://192.168.1.20:8080") && warning.contains(OPT_IN_FLAG));
    }

    #[test]
    fn enforce_refuses_with_the_message_and_reports_whether_the_opt_in_was_used() {
        assert_eq!(
            enforce("http://100.64.0.1:8080", false).unwrap(),
            Outcome::Allowed
        );
        assert_eq!(
            enforce("http://192.168.1.20:8080", true).unwrap(),
            Outcome::AllowedWarn
        );
        let lan = enforce("http://192.168.1.20:8080", false).unwrap_err();
        assert!(lan.to_string().contains(OPT_IN_FLAG));
        let public = enforce("http://demo.longhouse.ai", true).unwrap_err();
        assert!(public.to_string().contains("loopback and Tailscale"));
    }

    #[test]
    fn the_stored_opt_in_covers_only_the_address_it_was_stored_with() {
        let lan = "http://192.168.1.20:8080";
        let dir = tempfile::tempdir().unwrap();
        assert!(!stored_opt_in_for(dir.path(), lan));
        std::fs::write(
            dir.path().join("state.json"),
            r#"{"runtime_url":"http://192.168.1.20:8080/","allow_insecure_http":true}"#,
        )
        .unwrap();
        assert!(stored_opt_in_for(dir.path(), lan));
        assert!(stored_opt_in_for(dir.path(), " http://192.168.1.20:8080/ "));
        assert!(stored_opt_in_for(dir.path(), "HTTP://192.168.1.20:8080"));
        // A different host, or the same host on another port, is a new decision.
        assert!(!stored_opt_in_for(dir.path(), "http://192.168.1.99:8080"));
        assert!(!stored_opt_in_for(dir.path(), "http://192.168.1.20:9090"));
        std::fs::write(
            dir.path().join("state.json"),
            r#"{"runtime_url":"http://192.168.1.20:8080","allow_insecure_http":false}"#,
        )
        .unwrap();
        assert!(!stored_opt_in_for(dir.path(), lan));
    }

    #[test]
    fn enforce_for_machine_reads_the_stored_opt_in_for_that_address() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("state.json"),
            r#"{"runtime_url":"http://192.168.1.20:8080","allow_insecure_http":true}"#,
        )
        .unwrap();
        temp_env::with_var_unset(OPT_IN_ENV, || {
            assert_eq!(
                enforce_for_machine(dir.path(), "http://192.168.1.20:8080").unwrap(),
                Outcome::AllowedWarn
            );
            assert!(enforce_for_machine(dir.path(), "http://192.168.1.99:8080").is_err());
            assert!(enforce_for_machine(dir.path(), "http://demo.longhouse.ai").is_err());
            // Loopback needs no route evidence. A Tailscale address does,
            // which depends on this machine; the fakes below cover it.
            assert_eq!(
                enforce_for_machine(dir.path(), "http://127.0.0.1:8080").unwrap(),
                Outcome::Allowed
            );
        });
    }

    struct FakeNetwork {
        interfaces: Vec<InterfaceAddr>,
        resolved: std::io::Result<Vec<IpAddr>>,
        lookups: std::cell::Cell<usize>,
    }

    impl FakeNetwork {
        fn new(interfaces: Vec<InterfaceAddr>, resolved: &[&str]) -> Self {
            Self {
                interfaces,
                resolved: Ok(resolved.iter().map(|text| text.parse().unwrap()).collect()),
                lookups: std::cell::Cell::new(0),
            }
        }
    }

    impl LocalNetwork for FakeNetwork {
        fn interface_addrs(&self) -> Vec<InterfaceAddr> {
            self.interfaces.clone()
        }

        fn resolve(&self, _host: &str) -> std::io::Result<Vec<IpAddr>> {
            self.lookups.set(self.lookups.get() + 1);
            match &self.resolved {
                Ok(addresses) => Ok(addresses.clone()),
                Err(error) => Err(std::io::Error::new(error.kind(), error.to_string())),
            }
        }
    }

    fn tunnel(addr: &str) -> InterfaceAddr {
        InterfaceAddr {
            addr: addr.parse().unwrap(),
            up: true,
            point_to_point: true,
        }
    }

    fn wifi(addr: &str) -> InterfaceAddr {
        InterfaceAddr {
            addr: addr.parse().unwrap(),
            up: true,
            point_to_point: false,
        }
    }

    #[test]
    fn tailscale_counts_as_up_only_on_an_up_tunnel_with_a_tailscale_address() {
        assert!(tailscale_interface_up(&[
            wifi("192.168.1.20"),
            tunnel("100.64.0.2")
        ]));
        assert!(tailscale_interface_up(&[tunnel("fd7a:115c:a1e0::1")]));
        assert!(!tailscale_interface_up(&[]));
        assert!(!tailscale_interface_up(&[wifi("192.168.1.20")]));
        // Carrier-grade NAT hands out 100.64.0.0/10 on ordinary networks.
        assert!(!tailscale_interface_up(&[wifi("100.72.3.4")]));
        // Another tunnel (a work VPN) is not Tailscale.
        assert!(!tailscale_interface_up(&[tunnel("10.8.0.2")]));
        let mut down = tunnel("100.64.0.2");
        down.up = false;
        assert!(!tailscale_interface_up(&[down]));
    }

    #[test]
    fn a_tailscale_address_needs_tailscale_up_and_never_does_a_lookup() {
        let off = FakeNetwork::new(vec![wifi("192.168.1.20")], &[]);
        let problem = tailscale_route_problem("http://100.64.0.1:8080", &off).unwrap();
        assert!(
            problem.contains("Tailscale does not look connected"),
            "{problem}"
        );
        let on = FakeNetwork::new(vec![wifi("192.168.1.20"), tunnel("100.64.0.2")], &[]);
        assert_eq!(tailscale_route_problem("http://100.64.0.1:8080", &on), None);
        assert_eq!(
            tailscale_route_problem("http://[fd7a:115c:a1e0::2]:8080", &on),
            None
        );
        assert_eq!(off.lookups.get() + on.lookups.get(), 0);
    }

    #[test]
    fn tailscale_name_vectors_match_the_route_check() {
        // The engine refuses a .ts.net name that does not resolve only into
        // the tailnet even with the LAN opt-in, so only "allowed" passes here.
        for case in vectors()["tailscale_names"].as_array().unwrap() {
            let url = case["url"].as_str().unwrap();
            let resolved: Vec<&str> = case["resolves_to"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap())
                .collect();
            let network = FakeNetwork::new(vec![tunnel("100.64.0.2")], &resolved);
            let allowed = case["verdict"].as_str() == Some("allowed");
            assert_eq!(
                tailscale_route_problem(url, &network).is_none(),
                allowed,
                "{case}"
            );
        }
    }

    #[test]
    fn a_tailscale_name_must_resolve_only_to_tailscale_addresses() {
        let url = "http://box.tail1234.ts.net:8080";
        let up = || vec![tunnel("100.64.0.2")];
        let magic_dns = FakeNetwork::new(up(), &["100.101.102.103", "fd7a:115c:a1e0::9"]);
        assert_eq!(tailscale_route_problem(url, &magic_dns), None);

        let poisoned = FakeNetwork::new(up(), &["100.101.102.103", "203.0.113.7"]);
        let problem = tailscale_route_problem(url, &poisoned).unwrap();
        assert!(problem.contains("203.0.113.7"), "{problem}");

        let nothing = FakeNetwork::new(up(), &[]);
        assert!(tailscale_route_problem(url, &nothing).is_some());

        let mut failing = FakeNetwork::new(up(), &[]);
        failing.resolved = Err(std::io::Error::other("no such host"));
        let problem = tailscale_route_problem(url, &failing).unwrap();
        assert!(problem.contains("no such host"), "{problem}");

        // Tailscale down: refused before the name is ever looked up.
        let off = FakeNetwork::new(vec![wifi("192.168.1.20")], &["100.101.102.103"]);
        assert!(tailscale_route_problem(url, &off).is_some());
        assert_eq!(off.lookups.get(), 0);
    }

    #[test]
    fn route_evidence_is_asked_only_of_plain_http_to_a_tailscale_destination() {
        // Tailscale is down and every lookup would fail: none of these care.
        let mut off = FakeNetwork::new(vec![], &[]);
        off.resolved = Err(std::io::Error::other("offline"));
        for url in [
            "https://100.64.0.1:8080",
            "https://box.tail1234.ts.net",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://192.168.1.20:8080",
            "http://demo.longhouse.ai",
            "not a url",
        ] {
            assert_eq!(tailscale_route_problem(url, &off), None, "{url}");
        }
        assert!(tailscale_route_problem("HTTP://100.64.0.1:8080", &off).is_some());
        assert!(tailscale_route_problem("http://BOX.tail1234.TS.NET.:8080/", &off).is_some());
        assert_eq!(off.lookups.get(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn the_system_interface_list_includes_loopback() {
        let interfaces = SystemNetwork.interface_addrs();
        assert!(
            interfaces.iter().any(|entry| {
                entry.addr == IpAddr::V4(Ipv4Addr::LOCALHOST) && entry.up && !entry.point_to_point
            }),
            "missing IPv4 loopback: {interfaces:?}"
        );
        // Only require ::1 from getifaddrs when the host actually has IPv6 loopback enabled;
        // IPv6-disabled Linux containers have no ::1 interface. The AF_INET6 decoding path
        // itself is covered unconditionally by `ip_addr_from_sockaddr_decodes_ipv4_ipv6_and_ignores_other_families`.
        if std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok() {
            assert!(
                interfaces.iter().any(|entry| {
                    entry.addr == IpAddr::V6(Ipv6Addr::LOCALHOST)
                        && entry.up
                        && !entry.point_to_point
                }),
                "missing IPv6 loopback: {interfaces:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ip_addr_from_sockaddr_decodes_ipv4_ipv6_and_ignores_other_families() {
        assert_eq!(unsafe { ip_addr_from_sockaddr(std::ptr::null()) }, None);

        let mut sin: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        sin.sin_family = libc::AF_INET as libc::sa_family_t;
        sin.sin_addr.s_addr = u32::from(Ipv4Addr::new(100, 64, 1, 2)).to_be();
        assert_eq!(
            unsafe { ip_addr_from_sockaddr((&sin as *const libc::sockaddr_in).cast()) },
            Some(IpAddr::V4(Ipv4Addr::new(100, 64, 1, 2)))
        );

        let tailscale_v6: Ipv6Addr = "fd7a:115c:a1e0::1".parse().unwrap();
        let mut sin6: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
        sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        sin6.sin6_addr.s6_addr = tailscale_v6.octets();
        assert_eq!(
            unsafe { ip_addr_from_sockaddr((&sin6 as *const libc::sockaddr_in6).cast()) },
            Some(IpAddr::V6(tailscale_v6))
        );

        let mut unspec: libc::sockaddr = unsafe { std::mem::zeroed() };
        unspec.sa_family = libc::AF_UNSPEC as libc::sa_family_t;
        assert_eq!(unsafe { ip_addr_from_sockaddr(&unspec) }, None);
    }

    #[cfg(unix)]
    #[test]
    fn interface_addr_from_flags_decodes_up_and_point_to_point_bits() {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let neither = interface_addr_from_flags(ip, 0);
        assert!(!neither.up && !neither.point_to_point);

        let up_only = interface_addr_from_flags(ip, libc::IFF_UP);
        assert!(up_only.up && !up_only.point_to_point);

        let p2p_only = interface_addr_from_flags(ip, libc::IFF_POINTOPOINT);
        assert!(!p2p_only.up && p2p_only.point_to_point);

        let both = interface_addr_from_flags(ip, libc::IFF_UP | libc::IFF_POINTOPOINT);
        assert!(both.up && both.point_to_point);
    }

    #[test]
    fn outcome_usable_is_true_only_for_allowed_variants() {
        assert!(Outcome::Allowed.usable());
        assert!(Outcome::AllowedWarn.usable());
        assert!(!Outcome::RefusedLan.usable());
        assert!(!Outcome::RefusedPublic.usable());
        assert!(!Outcome::Invalid.usable());
    }

    #[test]
    fn parse_ipv4_rejects_signs_leading_zeros_and_overlong_octets() {
        assert_eq!(parse_ipv4("0.0.0.0"), Some(Ipv4Addr::new(0, 0, 0, 0)));
        assert_eq!(parse_ipv4("127.0.0.1"), Some(Ipv4Addr::LOCALHOST));
        // Rust's `u8::from_str` accepts leading '+', so explicit digit filtering matters.
        assert_eq!(parse_ipv4("127.+0.0.1"), None);
        assert_eq!(parse_ipv4("+10.0.0.1"), None);
        // Leading zeros could be parsed as octal by other components.
        assert_eq!(parse_ipv4("010.0.0.1"), None);
        assert_eq!(parse_ipv4("127.0.0.01"), None);
        assert_eq!(parse_ipv4("0001.0.0.1"), None);
        assert_eq!(parse_ipv4("1000.0.0.1"), None);
        assert_eq!(parse_ipv4("10..0.1"), None);
        assert_eq!(classify_host("010.0.0.1"), HostClass::Public);
        assert_eq!(classify_host("127.+0.0.1"), HostClass::Public);
        assert_eq!(classify_host(".ts.net"), HostClass::Public);
        assert_eq!(classify_host(".local"), HostClass::Public);
    }

    #[test]
    fn needs_tailscale_route_matches_only_plain_http_tailscale_destinations() {
        assert!(needs_tailscale_route("http://100.64.0.1:8080"));
        assert!(needs_tailscale_route("http://box.tail1234.ts.net:8080"));
        assert!(!needs_tailscale_route("https://100.64.0.1:8080"));
        assert!(!needs_tailscale_route("https://box.tail1234.ts.net"));
        assert!(!needs_tailscale_route("http://127.0.0.1:8080"));
        assert!(!needs_tailscale_route("http://192.168.1.20:8080"));
        assert!(!needs_tailscale_route("http://demo.longhouse.ai"));
    }

    #[test]
    fn env_opt_in_accepts_truthy_values_and_rejects_falsy_ones() {
        for truthy in ["1", "true", "TRUE", " yes ", "On"] {
            temp_env::with_var(OPT_IN_ENV, Some(truthy), || {
                assert!(env_opt_in(), "expected {truthy:?} to enable opt-in");
            });
        }
        for falsy in ["", "0", "false", "no", "off", "2"] {
            temp_env::with_var(OPT_IN_ENV, Some(falsy), || {
                assert!(!env_opt_in(), "expected {falsy:?} not to enable opt-in");
            });
        }
        temp_env::with_var_unset(OPT_IN_ENV, || {
            assert!(!env_opt_in());
        });
    }

    #[test]
    fn system_network_resolves_loopback_and_require_tailscale_route_enforces_errors() {
        let resolved = SystemNetwork.resolve("127.0.0.1").unwrap();
        assert!(
            resolved.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)),
            "{resolved:?}"
        );
        assert!(require_tailscale_route("http://127.0.0.1:8080").is_ok());
        assert!(
            require_tailscale_route("http://nonexistent-longhouse-test.invalid.ts.net:8080")
                .is_err()
        );
    }

    #[test]
    fn the_scheme_is_case_insensitive() {
        assert_eq!(
            split_http_scheme("HTTP://100.64.0.1:8080"),
            Some(("http", "100.64.0.1:8080"))
        );
        assert_eq!(
            split_http_scheme(" Https://demo.longhouse.ai/ "),
            Some(("https", "demo.longhouse.ai/"))
        );
        assert_eq!(split_http_scheme("ftp://x"), None);
        assert_eq!(split_http_scheme("100.64.0.1:8080"), None);
    }
}
