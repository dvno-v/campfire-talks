//! Opening the server's port on the home router, and working out which
//! address friends should use.
//!
//! UPnP is tried first. When no router answers it, or the router refuses,
//! the default gateway is asked with PCP and then NAT-PMP (see
//! [`crate::natpmp`]).
//!
//! Nothing here contacts a service outside the local network: the router is
//! the only thing asked, so a home connection behind carrier-grade NAT is
//! recognised from the router's own WAN address.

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
const DESCRIPTION: &str = "Campfire";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortState {
    /// The router forwards the port to this computer.
    Opened,
    /// No router answered UPnP, PCP, or NAT-PMP.
    NoRouter,
    /// Automatic port opening is switched off with `CAMPFIRE_HOST_NO_UPNP`,
    /// which covers all three protocols.
    Disabled,
    /// A router answered but refused the mapping.
    Refused(String),
    /// The router's own internet address is not public, so no mapping can
    /// make this computer reachable from outside.
    CarrierNat(IpAddr),
}

pub struct Report {
    pub port: u16,
    pub lan_ip: Option<IpAddr>,
    /// Public address as reported by the router, if it is public.
    pub public_ip: Option<IpAddr>,
    pub state: PortState,
}

impl Report {
    pub fn summary(&self) -> String {
        let port = self.port;
        match &self.state {
            PortState::Opened => format!("UDP port {port} is open on your router."),
            PortState::NoRouter => {
                "No router offered automatic port opening (UPnP, PCP, or NAT-PMP).".into()
            }
            PortState::Disabled => "Automatic port opening is switched off.".into(),
            PortState::Refused(reason) => {
                format!("Your router wouldn't open the port: {reason}.")
            }
            PortState::CarrierNat(ip) => format!(
                "Your router's internet address ({ip}) is shared with other customers of your provider (carrier-grade NAT)."
            ),
        }
    }

    pub fn advice(&self) -> String {
        let port = self.port;
        let lan = self
            .lan_ip
            .map_or_else(|| "this computer".into(), |ip| ip.to_string());
        match &self.state {
            PortState::Opened => "Friends anywhere can join with the invite links below.".into(),
            PortState::NoRouter | PortState::Disabled | PortState::Refused(_) => format!(
                "Friends on your own network can join already. For everyone else, forward UDP port {port} to {lan} in your router's settings and enter your public address below."
            ),
            PortState::CarrierNat(_) => "Friends outside your home can't reach this computer. Ask your provider for a public IPv4 address, or run the server on a VPS. Friends on your own network can still join.".into(),
        }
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

    pub async fn renew(&mut self) -> anyhow::Result<()> {
        match &mut self.0 {
            Kind::Upnp {
                gateway,
                local,
                port,
                lease,
            } => upnp_add_port(gateway, *local, *port, *lease).await?,
            Kind::Pmp(mapping) => {
                mapping.renew().await?;
                let (wanted, granted) = (mapping.internal_port(), mapping.external_port());
                if granted != wanted {
                    anyhow::bail!("the router moved it to port {granted}");
                }
            }
        }
        Ok(())
    }

    pub async fn remove(self) {
        match self.0 {
            Kind::Upnp { gateway, port, .. } => {
                let _ = gateway.remove_port(PortMappingProtocol::UDP, port).await;
            }
            Kind::Pmp(mapping) => {
                let _ = mapping.remove().await;
            }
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
pub async fn open_port(port: u16) -> (Report, Option<Mapping>) {
    if std::env::var_os("CAMPFIRE_HOST_NO_UPNP").is_some_and(|value| value == "1") {
        let report = Report {
            port,
            lan_ip: lan_ip_towards(None),
            public_ip: None,
            state: PortState::Disabled,
        };
        return (report, None);
    }
    let (report, mapping) = open_with_upnp(port).await;
    if matches!(report.state, PortState::NoRouter | PortState::Refused(_))
        && let Some(gateway) = natpmp::default_gateway()
    {
        let gateway = SocketAddr::from((gateway, natpmp::PORT));
        return open_with_pcp_or_natpmp(port, gateway, report).await;
    }
    (report, mapping)
}

async fn open_with_upnp(port: u16) -> (Report, Option<Mapping>) {
    let mut options = SearchOptions::default();
    options.timeout = Some(SEARCH_TIMEOUT);
    let gateway = match tokio::time::timeout(SEARCH_TIMEOUT * 2, search_gateway(options)).await {
        Ok(Ok(gateway)) => gateway,
        _ => {
            let report = Report {
                port,
                lan_ip: lan_ip_towards(None),
                public_ip: None,
                state: PortState::NoRouter,
            };
            return (report, None);
        }
    };
    let lan_ip = lan_ip_towards(Some(gateway.addr));
    let wan_ip = gateway.get_external_ip().await.ok();
    if let Some(wan) = wan_ip
        && !is_public(wan)
    {
        let report = Report {
            port,
            lan_ip,
            public_ip: None,
            state: PortState::CarrierNat(wan),
        };
        return (report, None);
    }
    let Some(lan) = lan_ip else {
        let state = PortState::Refused("couldn't tell which address this computer has".into());
        return (
            Report {
                port,
                lan_ip,
                public_ip: wan_ip,
                state,
            },
            None,
        );
    };
    let local = SocketAddr::new(lan, port);
    let mut lease = LEASE_SECONDS;
    let mut result = upnp_add_port(&gateway, local, port, lease).await;
    if matches!(result, Err(AddPortError::OnlyPermanentLeasesSupported)) {
        lease = 0;
        result = upnp_add_port(&gateway, local, port, lease).await;
    }
    match result {
        Ok(()) => (
            Report {
                port,
                lan_ip,
                public_ip: wan_ip,
                state: PortState::Opened,
            },
            Some(Mapping(Kind::Upnp {
                gateway,
                local,
                port,
                lease,
            })),
        ),
        Err(error) => {
            let state = PortState::Refused(error.to_string());
            (
                Report {
                    port,
                    lan_ip,
                    public_ip: wan_ip,
                    state,
                },
                None,
            )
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
    let lan_ip = Some(mapping.internal_ip());
    let public_ip = mapping.external_ip();
    let granted = mapping.external_port();
    let state = match public_ip {
        Some(ip) if !is_public(ip) => PortState::CarrierNat(ip),
        // Invite links carry the server's own port, so a different
        // external port would not help.
        _ if granted != port => {
            PortState::Refused(format!("it offered UDP port {granted} instead of {port}"))
        }
        _ => PortState::Opened,
    };
    let report = Report {
        port,
        lan_ip,
        public_ip: public_ip.filter(|ip| is_public(*ip)),
        state,
    };
    if report.state == PortState::Opened {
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
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            let shared = a == 100 && (64..128).contains(&b);
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_documentation()
                || shared)
        }
        IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            let unique_local = first & 0xfe00 == 0xfc00;
            let link_local = first & 0xffc0 == 0xfe80;
            !(ip.is_loopback() || ip.is_unspecified() || unique_local || link_local)
        }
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
            port: 7443,
            lan_ip: Some("192.168.1.20".parse().unwrap()),
            public_ip: Some("198.51.100.7".parse().unwrap()),
            state,
        };
        assert_eq!(report(PortState::Opened).advertise_host(), "198.51.100.7");
        assert_eq!(report(PortState::NoRouter).advertise_host(), "192.168.1.20");
        let nat = PortState::CarrierNat("100.64.1.1".parse().unwrap());
        assert_eq!(report(nat).advertise_host(), "192.168.1.20");
    }

    fn upnp_report(state: PortState) -> Report {
        Report {
            port: 7443,
            lan_ip: Some("192.168.1.20".parse().unwrap()),
            public_ip: None,
            state,
        }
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
        let mut mapping = mapping.expect("a mapping");
        assert_eq!(mapping.renew_every(), RENEW_EVERY);
        mapping.renew().await.unwrap();
        mapping.remove().await;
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
        // A ten-minute lease is renewed every five minutes.
        assert_eq!(mapping.unwrap().renew_every(), Duration::from_secs(300));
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
        assert_eq!(
            report.summary(),
            "Your router wouldn't open the port: port mapping is switched off or not allowed (PCP)."
        );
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
