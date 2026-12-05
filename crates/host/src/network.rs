//! Opening the server's port on the home router, and working out which
//! address friends should use.
//!
//! UPnP is tried first. When no router answers it, or the router refuses,
//! the default gateway is asked with PCP and then NAT-PMP (see
//! [`crate::natpmp`]).
//!
//! Nothing here contacts a service outside the local network: the router is
//! the only thing asked, so a home connection behind carrier-grade NAT, or
//! behind a second router, is recognised from the router's own WAN address.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use igd_next::aio::Gateway;
use igd_next::aio::tokio::{Tokio, search_gateway};
use igd_next::{AddPortError, PortMappingProtocol, SearchOptions};

use crate::natpmp;

/// Ask for an hour and renew every half hour, so a mapping disappears soon
/// after the manager stops even if it could not remove it.
pub const LEASE_SECONDS: u32 = 60 * 60;
pub const RENEW_EVERY: Duration = Duration::from_secs(30 * 60);
/// Renew no more often than this, however short a lease the router grants.
const SHORTEST_RENEW_INTERVAL: Duration = Duration::from_secs(60);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
const SSDP_PORT: u16 = 1900;
const DESCRIPTION: &str = "Campfire";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortState {
    /// The router forwards the port to this computer, and its internet
    /// address is public.
    Opened,
    /// The router forwards the port, but didn't give a usable internet
    /// address to put in invite links.
    NoAddress,
    /// No router answered UPnP, PCP, or NAT-PMP.
    NoRouter,
    /// Automatic port opening is switched off with `CAMPFIRE_HOST_NO_UPNP`,
    /// which covers all three protocols.
    Disabled,
    /// A router answered but refused the mapping.
    Refused(String),
    /// The router's internet address is in 100.64.0.0/10: the provider
    /// shares it among customers, so no mapping can make this computer
    /// reachable from outside.
    CarrierNat(IpAddr),
    /// The router's internet address is a home-network one: another router
    /// or modem sits between it and the internet, and the port has to be
    /// forwarded on that one too.
    BehindAnotherRouter(IpAddr),
}

pub struct Report {
    pub port: u16,
    pub lan_ip: Option<IpAddr>,
    /// Public address as reported by the router, if it is public.
    pub public_ip: Option<IpAddr>,
    pub state: PortState,
    /// The protocol that forwarded the port on this computer's router.
    pub mapped_by: Option<&'static str>,
    /// The router only took a forward that never expires.
    pub permanent: bool,
}

/// What a router's internet (WAN) address says about the connection.
enum Wan {
    Public(IpAddr),
    /// 100.64.0.0/10, carrier-grade NAT.
    Shared(IpAddr),
    /// A home-network address: double NAT.
    Private(IpAddr),
    /// Missing, or nothing usable like 0.0.0.0.
    Unknown,
}

fn wan(ip: Option<IpAddr>) -> Wan {
    match ip {
        Some(ip) if is_public(ip) => Wan::Public(ip),
        Some(ip) if is_shared(ip) => Wan::Shared(ip),
        Some(ip) if is_home_network(ip) => Wan::Private(ip),
        _ => Wan::Unknown,
    }
}

const SOMEONE_ELSE: &str = "Friends outside your home can't reach this computer yet.";

impl Report {
    fn new(port: u16, lan_ip: Option<IpAddr>, state: PortState) -> Self {
        Self {
            port,
            lan_ip,
            public_ip: None,
            state,
            mapped_by: None,
            permanent: false,
        }
    }

    /// The state for a router that forwarded the port and has `wan` as its
    /// internet address.
    fn mapped(&mut self, wan_ip: Option<IpAddr>) {
        (self.state, self.public_ip) = match wan(wan_ip) {
            Wan::Public(ip) => (PortState::Opened, Some(ip)),
            Wan::Shared(ip) => (PortState::CarrierNat(ip), None),
            Wan::Private(ip) => (PortState::BehindAnotherRouter(ip), None),
            Wan::Unknown => (PortState::NoAddress, None),
        };
    }

    /// After renewing the mapping: the router's internet address may have
    /// changed, as home addresses do. `None` (the router didn't say) keeps
    /// what was known. Returns whether anything changed.
    pub fn renewed(&mut self, wan_ip: Option<IpAddr>) -> bool {
        if wan_ip.is_none() {
            return false;
        }
        let before = (self.state.clone(), self.public_ip);
        self.mapped(wan_ip);
        before != (self.state.clone(), self.public_ip)
    }

    /// One plain sentence: can friends get in?
    pub fn headline(&self) -> String {
        match &self.state {
            PortState::Opened => "Friends anywhere can join.".into(),
            PortState::CarrierNat(_) => {
                "Friends outside your home can't reach this computer.".into()
            }
            _ => SOMEONE_ELSE.into(),
        }
    }

    /// What to do about it, in plain words.
    pub fn advice(&self) -> String {
        match &self.state {
            PortState::Opened => String::new(),
            PortState::NoRouter | PortState::Disabled | PortState::Refused(_) => {
                "Friends on your own network can join already. For everyone else, a setting on your router needs changing: see Details.".into()
            }
            PortState::NoAddress => {
                "Your router opened the way in but didn't say your internet address. Enter it below; your router's status page shows it.".into()
            }
            PortState::CarrierNat(_) => {
                "Your internet provider shares one internet address among several customers, so nobody outside can connect in. Ask your provider for a public IPv4 address, or run the server on a rented server instead. Friends on your own network can still join.".into()
            }
            PortState::BehindAnotherRouter(_) => {
                "Your router is plugged into another router or modem, often your provider's. That one needs a setting changed too: see Details. Friends on your own network can join already.".into()
            }
        }
    }

    /// The technical detail, for the curious and for whoever changes the
    /// router's settings.
    pub fn details(&self) -> String {
        let port = self.port;
        let lan = self
            .lan_ip
            .map_or_else(|| "this computer".into(), |ip| ip.to_string());
        let forward = format!(
            "In your router's settings, look for “port forwarding” and forward UDP port {port} to {lan}. Then enter your internet address below."
        );
        let mut details = match &self.state {
            PortState::Opened => format!(
                "UDP port {port} is open on your router{}. Its internet address is {}.",
                self.protocol(),
                self.public_ip
                    .map_or_else(|| "unknown".into(), |ip| ip.to_string())
            ),
            PortState::NoAddress => format!(
                "UDP port {port} is open on your router{}, but the router didn't report its internet (WAN) address.",
                self.protocol()
            ),
            PortState::NoRouter => format!(
                "No router offered automatic port opening (UPnP, PCP, or NAT-PMP). {forward}"
            ),
            PortState::Disabled => {
                format!("Automatic port opening is switched off (CAMPFIRE_HOST_NO_UPNP). {forward}")
            }
            PortState::Refused(reason) => {
                format!("Your router wouldn't open the port: {reason}. {forward}")
            }
            PortState::CarrierNat(ip) => format!(
                "Your router's internet address, {ip}, is in the range providers use for carrier-grade NAT (100.64.0.0/10)."
            ),
            PortState::BehindAnotherRouter(ip) => {
                let here = if self.mapped_by.is_some() {
                    format!(
                        "This router forwards UDP port {port} to {lan} already{}.",
                        self.protocol()
                    )
                } else {
                    format!("Forward UDP port {port} on this router to {lan} too.")
                };
                format!(
                    "Your router's internet address, {ip}, is a home-network address, so another router or modem sits in front of it. In that one's settings, forward UDP port {port} to {ip}. {here} Then enter your internet address below."
                )
            }
        };
        if self.permanent {
            details.push_str(
                " Your router only accepts port openings that never expire, so Campfire Host closes it when the server stops, or the next time it starts if it was closed unexpectedly.",
            );
        }
        details
    }

    fn protocol(&self) -> String {
        self.mapped_by
            .map(|protocol| format!(" (opened with {protocol})"))
            .unwrap_or_default()
    }

    /// The host to put in invite links: the public address when the port is
    /// reachable from outside, otherwise this computer's LAN address.
    pub fn advertise_host(&self) -> String {
        match (&self.state, self.public_ip, self.lan_ip) {
            (PortState::Opened, Some(public), _) => public.to_string(),
            (_, _, Some(lan)) => lan.to_string(),
            _ => Ipv4Addr::LOCALHOST.to_string(),
        }
    }
}

/// A port mapping to renew and finally remove, with the protocol that made
/// it.
pub struct Mapping(Kind);

enum Kind {
    Upnp {
        gateway: Gateway<Tokio>,
        local: SocketAddr,
        port: u16,
        /// 0 for a mapping that never expires.
        lease: u32,
    },
    /// PCP or NAT-PMP.
    Pmp(natpmp::PortMapping),
}

impl Mapping {
    /// How often to renew: every half hour, or at half the lease when the
    /// router granted less than an hour.
    pub fn renew_every(&self) -> Duration {
        let lease = match &self.0 {
            Kind::Upnp { lease, .. } => *lease,
            Kind::Pmp(mapping) => mapping.lifetime(),
        };
        if lease == 0 {
            return RENEW_EVERY;
        }
        (Duration::from_secs(lease.into()) / 2).clamp(SHORTEST_RENEW_INTERVAL, RENEW_EVERY)
    }

    /// The router and port of a UPnP mapping that never expires.
    pub fn permanent(&self) -> Option<(IpAddr, u16)> {
        match &self.0 {
            Kind::Upnp {
                gateway,
                port,
                lease: 0,
                ..
            } => Some((gateway.addr.ip(), *port)),
            _ => None,
        }
    }

    /// Ask for the mapping again. Returns the router's internet address,
    /// asked afresh, or `None` if it didn't say.
    pub async fn renew(&mut self) -> anyhow::Result<Option<IpAddr>> {
        match &mut self.0 {
            Kind::Upnp {
                gateway,
                local,
                port,
                lease,
            } => {
                upnp_add_port(gateway, *local, *port, *lease).await?;
                Ok(gateway.get_external_ip().await.ok())
            }
            Kind::Pmp(mapping) => {
                mapping.renew().await?;
                let (wanted, granted) = (mapping.internal_port(), mapping.external_port());
                if granted != wanted {
                    anyhow::bail!("the router moved it to port {granted}");
                }
                if let Err(error) = mapping.refresh_external_ip().await {
                    tracing::warn!("the router didn't say its internet address: {error}");
                    return Ok(None);
                }
                Ok(mapping.external_ip())
            }
        }
    }

    /// Remove the mapping. Returns whether the router confirmed it.
    pub async fn remove(self) -> bool {
        match self.0 {
            Kind::Upnp { gateway, port, .. } => gateway
                .remove_port(PortMappingProtocol::UDP, port)
                .await
                .is_ok(),
            Kind::Pmp(mapping) => mapping.remove().await.is_ok(),
        }
    }
}

async fn upnp_add_port(
    gateway: &Gateway<Tokio>,
    local: SocketAddr,
    port: u16,
    lease: u32,
) -> Result<(), AddPortError> {
    gateway
        .add_port(PortMappingProtocol::UDP, port, local, lease, DESCRIPTION)
        .await
}

/// Find the router, check its WAN address, and forward `port` to this
/// computer. Never fails: problems are described in the report.
///
/// `stale` is a never-expiring UPnP mapping (router and port) left from an
/// earlier run; it is removed if that router answers.
pub async fn open_port(port: u16, stale: Option<(IpAddr, u16)>) -> (Report, Option<Mapping>) {
    if std::env::var_os("CAMPFIRE_HOST_NO_UPNP").is_some_and(|value| value == "1") {
        let report = Report::new(port, lan_ip_towards(None), PortState::Disabled);
        return (report, None);
    }
    let (report, mapping) = open_with_upnp(port, stale).await;
    if matches!(report.state, PortState::NoRouter | PortState::Refused(_))
        && let Some(gateway) = natpmp::default_gateway()
    {
        let gateway = SocketAddr::from((gateway, natpmp::PORT));
        return open_with_pcp_or_natpmp(port, gateway, report).await;
    }
    (report, mapping)
}

/// The UPnP router. When the system says which device is the default
/// gateway, only that one is believed: any device on the network can answer
/// a UPnP search.
async fn find_upnp_gateway() -> Option<Gateway<Tokio>> {
    let search = |to: Option<SocketAddr>| async move {
        let mut options = SearchOptions::default();
        options.timeout = Some(SEARCH_TIMEOUT);
        if let Some(to) = to {
            options.broadcast_address = to;
        }
        tokio::time::timeout(SEARCH_TIMEOUT * 2, search_gateway(options))
            .await
            .ok()?
            .ok()
    };
    let found = search(None).await?;
    let Some(router) = natpmp::known_gateway().map(IpAddr::V4) else {
        return Some(found);
    };
    if found.addr.ip() == router {
        return Some(found);
    }
    tracing::info!(
        "ignoring a UPnP answer from {}, which isn't the router {router}",
        found.addr.ip()
    );
    // Ask the router directly instead.
    search(Some(SocketAddr::new(router, SSDP_PORT)))
        .await
        .filter(|gateway| gateway.addr.ip() == router)
}

async fn open_with_upnp(port: u16, stale: Option<(IpAddr, u16)>) -> (Report, Option<Mapping>) {
    let Some(gateway) = find_upnp_gateway().await else {
        let report = Report::new(port, lan_ip_towards(None), PortState::NoRouter);
        return (report, None);
    };
    if let Some((router, old_port)) = stale
        && router == gateway.addr.ip()
    {
        match gateway
            .remove_port(PortMappingProtocol::UDP, old_port)
            .await
        {
            Ok(()) => tracing::info!("removed the router port {old_port} left from last time"),
            Err(error) => tracing::info!("no router port {old_port} left from last time: {error}"),
        }
    }
    let lan_ip = lan_ip_towards(Some(gateway.addr));
    let wan_ip = gateway.get_external_ip().await.ok();
    if let Wan::Shared(wan) = wan(wan_ip) {
        return (Report::new(port, lan_ip, PortState::CarrierNat(wan)), None);
    }
    let Some(lan) = lan_ip else {
        let state = PortState::Refused("couldn't tell which address this computer has".into());
        return (Report::new(port, lan_ip, state), None);
    };
    let local = SocketAddr::new(lan, port);
    let mut lease = LEASE_SECONDS;
    let mut result = upnp_add_port(&gateway, local, port, lease).await;
    if matches!(result, Err(AddPortError::OnlyPermanentLeasesSupported)) {
        lease = 0;
        result = upnp_add_port(&gateway, local, port, lease).await;
    }
    let mut report = Report::new(port, lan_ip, PortState::NoRouter);
    match result {
        Ok(()) => {
            report.mapped(wan_ip);
            report.mapped_by = Some("UPnP");
            report.permanent = lease == 0;
            let mapping = Mapping(Kind::Upnp {
                gateway,
                local,
                port,
                lease,
            });
            (report, Some(mapping))
        }
        Err(error) => {
            report.state = match wan(wan_ip) {
                // The port has to be forwarded by hand on both routers.
                Wan::Private(ip) => PortState::BehindAnotherRouter(ip),
                _ => PortState::Refused(error.to_string()),
            };
            (report, None)
        }
    }
}

/// Ask `gateway` (the router's address and port 5351) with PCP, then
/// NAT-PMP, after UPnP found no router or was refused. What UPnP found
/// stands unless the router answers; when both refuse, UPnP's reason is
/// kept.
async fn open_with_pcp_or_natpmp(
    port: u16,
    gateway: SocketAddr,
    upnp: Report,
) -> (Report, Option<Mapping>) {
    let mapping = match natpmp::map_udp(gateway, port, LEASE_SECONDS).await {
        Ok(mapping) => mapping,
        Err(error @ natpmp::Error::Refused { .. })
            if !matches!(upnp.state, PortState::Refused(_)) =>
        {
            let state = PortState::Refused(error.to_string());
            return (Report { state, ..upnp }, None);
        }
        Err(_) => return (upnp, None),
    };
    let mut report = Report::new(port, Some(mapping.internal_ip()), PortState::NoRouter);
    let granted = mapping.external_port();
    report.mapped(mapping.external_ip());
    if !matches!(report.state, PortState::CarrierNat(_)) && granted != port {
        // Invite links carry the server's own port, so a different
        // external port would not help.
        report.state =
            PortState::Refused(format!("it offered UDP port {granted} instead of {port}"));
        report.public_ip = None;
    }
    if matches!(
        report.state,
        PortState::Opened | PortState::NoAddress | PortState::BehindAnotherRouter(_)
    ) {
        report.mapped_by = Some(match mapping.protocol() {
            natpmp::Protocol::Pcp => "PCP",
            natpmp::Protocol::NatPmp => "NAT-PMP",
        });
        (report, Some(Mapping(Kind::Pmp(mapping))))
    } else {
        let _ = mapping.remove().await;
        (report, None)
    }
}

/// The local address the OS would use to reach `target` (or the internet).
/// Connecting a UDP socket sends nothing; it only consults the routing table.
pub(crate) fn lan_ip_towards(target: Option<SocketAddr>) -> Option<IpAddr> {
    let target = target.unwrap_or_else(|| SocketAddr::from(([192, 0, 2, 1], 9)));
    let bind: SocketAddr = if target.is_ipv6() {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    };
    let socket = UdpSocket::bind(bind).ok()?;
    socket.connect(target).ok()?;
    Some(socket.local_addr().ok()?.ip()).filter(|ip| !ip.is_unspecified())
}

/// Whether an address is reachable from the public internet.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || is_shared(ip))
        }
        IpAddr::V6(v6) => {
            let link_local = v6.segments()[0] & 0xffc0 == 0xfe80;
            !(v6.is_loopback() || v6.is_unspecified() || is_home_network(ip) || link_local)
        }
    }
}

/// 100.64.0.0/10, which internet providers use for carrier-grade NAT.
fn is_shared(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            a == 100 && (64..128).contains(&b)
        }
        IpAddr::V6(_) => false,
    }
}

/// An address for a home network: 10.0.0.0/8, 172.16.0.0/12,
/// 192.168.0.0/16, or an IPv6 unique local address.
fn is_home_network(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_private(),
        IpAddr::V6(ip) => ip.segments()[0] & 0xfe00 == 0xfc00,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::natpmp::fake::{FakeGateway, Router, Speaks, closed_port};

    #[test]
    fn recognises_addresses_that_are_not_public() {
        for private in [
            "10.1.2.3",
            "192.168.1.1",
            "172.16.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.1.1",
            "fd00::1",
            "fe80::1",
            "::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in ["203.0.114.1", "100.128.0.1", "8.8.8.8", "2001:4860::8888"] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn advertises_the_public_address_only_when_the_port_is_open() {
        let report = |state| Report {
            public_ip: Some("198.51.100.7".parse().unwrap()),
            ..Report::new(7443, Some("192.168.1.20".parse().unwrap()), state)
        };
        assert_eq!(report(PortState::Opened).advertise_host(), "198.51.100.7");
        assert_eq!(report(PortState::NoRouter).advertise_host(), "192.168.1.20");
        let nat = PortState::CarrierNat("100.64.1.1".parse().unwrap());
        assert_eq!(report(nat).advertise_host(), "192.168.1.20");
    }

    #[test]
    fn tells_carrier_grade_nat_from_a_second_router() {
        let mut report = upnp_report(PortState::NoRouter);
        report.mapped(Some("100.64.3.4".parse().unwrap()));
        assert_eq!(
            report.state,
            PortState::CarrierNat("100.64.3.4".parse().unwrap())
        );
        assert!(report.advice().contains("provider"));
        for private in ["192.168.0.2", "10.0.0.5", "172.20.1.1"] {
            report.mapped(Some(private.parse().unwrap()));
            assert_eq!(
                report.state,
                PortState::BehindAnotherRouter(private.parse().unwrap())
            );
            assert!(report.advice().contains("another router or modem"));
            assert!(
                report
                    .details()
                    .contains(&format!("forward UDP port 7443 to {private}"))
            );
        }
    }

    #[test]
    fn a_missing_internet_address_is_not_reachable_from_outside() {
        let mut report = upnp_report(PortState::NoRouter);
        report.mapped(None);
        assert_eq!(report.state, PortState::NoAddress);
        assert_eq!(report.headline(), SOMEONE_ELSE);
        assert_eq!(report.advertise_host(), "192.168.1.20");
        report.mapped(Some(Ipv4Addr::UNSPECIFIED.into()));
        assert_eq!(report.state, PortState::NoAddress);
    }

    #[test]
    fn a_new_internet_address_is_picked_up_on_renewal() {
        let mut report = upnp_report(PortState::NoRouter);
        report.mapped(Some("203.0.114.7".parse().unwrap()));
        assert_eq!(report.headline(), "Friends anywhere can join.");
        assert!(!report.renewed(None), "not saying keeps what was known");
        assert!(!report.renewed(Some("203.0.114.7".parse().unwrap())));
        assert!(report.renewed(Some("203.0.114.9".parse().unwrap())));
        assert_eq!(report.advertise_host(), "203.0.114.9");
        assert!(report.renewed(Some("100.64.0.1".parse().unwrap())));
        assert_eq!(report.advertise_host(), "192.168.1.20");
    }

    #[test]
    fn plain_words_first_and_jargon_in_the_details() {
        let report = upnp_report(PortState::NoRouter);
        for plain in [report.headline(), report.advice()] {
            for jargon in ["UDP", "UPnP", "NAT", "forward"] {
                assert!(!plain.contains(jargon), "{plain}");
            }
        }
        assert!(
            report
                .details()
                .contains("forward UDP port 7443 to 192.168.1.20")
        );
        let permanent = Report {
            permanent: true,
            mapped_by: Some("UPnP"),
            ..upnp_report(PortState::Opened)
        };
        assert!(permanent.details().contains("never expire"));
    }

    fn upnp_report(state: PortState) -> Report {
        Report::new(7443, Some("192.168.1.20".parse().unwrap()), state)
    }

    #[tokio::test]
    async fn opens_the_port_with_pcp_when_upnp_finds_no_router() {
        let gateway = FakeGateway::start(Router::default()).await;
        let (report, mapping) =
            open_with_pcp_or_natpmp(7443, gateway.addr, upnp_report(PortState::NoRouter)).await;
        assert_eq!(report.state, PortState::Opened);
        assert_eq!(report.public_ip, Some("203.0.114.7".parse().unwrap()));
        assert_eq!(report.lan_ip, Some(Ipv4Addr::LOCALHOST.into()));
        assert_eq!(report.advertise_host(), "203.0.114.7");
        assert_eq!(report.mapped_by, Some("PCP"));
        let mut mapping = mapping.expect("a mapping");
        assert_eq!(mapping.renew_every(), RENEW_EVERY);
        assert_eq!(
            mapping.renew().await.unwrap(),
            Some("203.0.114.7".parse().unwrap())
        );
        assert!(mapping.remove().await);
        let lifetimes: Vec<_> = gateway
            .requests()
            .iter()
            .map(|request| u32::from_be_bytes(request[4..8].try_into().unwrap()))
            .collect();
        assert_eq!(lifetimes, [3600, 3600, 0]);
    }

    #[tokio::test]
    async fn opens_the_port_with_natpmp_when_upnp_is_refused() {
        let router = Router {
            speaks: Speaks::NatPmp,
            max_lifetime: 600,
            ..Router::default()
        };
        let gateway = FakeGateway::start(router).await;
        let upnp = upnp_report(PortState::Refused("no".into()));
        let (report, mapping) = open_with_pcp_or_natpmp(7443, gateway.addr, upnp).await;
        assert_eq!(report.state, PortState::Opened);
        assert_eq!(report.public_ip, Some("203.0.114.7".parse().unwrap()));
        assert_eq!(report.mapped_by, Some("NAT-PMP"));
        // A ten-minute lease is renewed every five minutes.
        let mut mapping = mapping.unwrap();
        assert_eq!(mapping.renew_every(), Duration::from_secs(300));
        // Renewing asks for the internet address again too.
        assert_eq!(
            mapping.renew().await.unwrap(),
            Some("203.0.114.7".parse().unwrap())
        );
        assert_eq!(gateway.requests().last().unwrap()[..], [0, 0]);
    }

    #[tokio::test]
    async fn keeps_the_mapping_behind_a_second_router() {
        let router = Router {
            external_ip: Ipv4Addr::new(192, 168, 0, 2),
            ..Router::default()
        };
        let gateway = FakeGateway::start(router).await;
        let (report, mapping) =
            open_with_pcp_or_natpmp(7443, gateway.addr, upnp_report(PortState::NoRouter)).await;
        assert_eq!(
            report.state,
            PortState::BehindAnotherRouter("192.168.0.2".parse().unwrap())
        );
        assert!(
            mapping.is_some(),
            "this router's half of the work stays done"
        );
        assert!(report.details().contains("already"));
    }

    #[tokio::test]
    async fn reports_carrier_grade_nat_from_pcp_and_removes_the_mapping() {
        let router = Router {
            external_ip: Ipv4Addr::new(100, 64, 0, 9),
            ..Router::default()
        };
        let gateway = FakeGateway::start(router).await;
        let (report, mapping) =
            open_with_pcp_or_natpmp(7443, gateway.addr, upnp_report(PortState::NoRouter)).await;
        assert_eq!(
            report.state,
            PortState::CarrierNat("100.64.0.9".parse().unwrap())
        );
        assert!(mapping.is_none());
        let requests = gateway.requests();
        assert_eq!(requests.len(), 2, "mapped, then deleted");
        assert_eq!(requests[1][4..8], [0, 0, 0, 0]);
    }

    #[tokio::test]
    async fn refuses_a_different_external_port() {
        let router = Router {
            port_offset: 1,
            ..Router::default()
        };
        let gateway = FakeGateway::start(router).await;
        let (report, mapping) =
            open_with_pcp_or_natpmp(7443, gateway.addr, upnp_report(PortState::NoRouter)).await;
        assert_eq!(
            report.state,
            PortState::Refused("it offered UDP port 7444 instead of 7443".into())
        );
        assert_eq!(report.advertise_host(), "127.0.0.1");
        assert!(mapping.is_none());
        assert_eq!(gateway.requests().len(), 2, "mapped, then deleted");
    }

    #[tokio::test]
    async fn explains_a_pcp_refusal_when_upnp_found_nothing() {
        let router = Router {
            refuse: Some(2),
            ..Router::default()
        };
        let gateway = FakeGateway::start(router).await;
        let (report, mapping) =
            open_with_pcp_or_natpmp(7443, gateway.addr, upnp_report(PortState::NoRouter)).await;
        assert!(report.details().starts_with(
            "Your router wouldn't open the port: port mapping is switched off or not allowed (PCP)."
        ));
        assert_eq!(report.lan_ip, Some("192.168.1.20".parse().unwrap()));
        assert!(mapping.is_none());

        // When UPnP refused too, its reason stands.
        let upnp = upnp_report(PortState::Refused("UPnP said no".into()));
        let (report, _) = open_with_pcp_or_natpmp(7443, gateway.addr, upnp).await;
        assert_eq!(report.state, PortState::Refused("UPnP said no".into()));
    }

    #[tokio::test]
    async fn keeps_the_upnp_report_when_nothing_answers() {
        let (report, mapping) =
            open_with_pcp_or_natpmp(7443, closed_port(), upnp_report(PortState::NoRouter)).await;
        assert_eq!(report.state, PortState::NoRouter);
        assert_eq!(report.lan_ip, Some("192.168.1.20".parse().unwrap()));
        assert!(mapping.is_none());
    }
}
