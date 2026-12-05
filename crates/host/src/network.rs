//! Opening the server's port on the home router with UPnP, and working out
//! which address friends should use.
//!
//! Nothing here contacts a service outside the local network: the router is
//! the only thing asked, so a home connection behind carrier-grade NAT is
//! recognised from the router's own WAN address.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use igd_next::aio::Gateway;
use igd_next::aio::tokio::{Tokio, search_gateway};
use igd_next::{AddPortError, PortMappingProtocol, SearchOptions};

/// Ask for an hour and renew every half hour, so a mapping disappears soon
/// after the manager stops even if it could not remove it.
pub const LEASE_SECONDS: u32 = 60 * 60;
pub const RENEW_EVERY: Duration = Duration::from_secs(30 * 60);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(5);
const DESCRIPTION: &str = "Campfire";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortState {
    /// The router forwards the port to this computer.
    Opened,
    /// No router answered UPnP discovery.
    NoRouter,
    /// Automatic port opening is switched off with `CAMPFIRE_HOST_NO_UPNP`.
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
            PortState::NoRouter => "No router offered automatic port opening (UPnP).".into(),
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

/// A port mapping to renew and finally remove.
pub struct Mapping {
    gateway: Gateway<Tokio>,
    local: SocketAddr,
    port: u16,
    lease: u32,
}

impl Mapping {
    pub async fn renew(&self) -> Result<(), AddPortError> {
        self.gateway
            .add_port(
                PortMappingProtocol::UDP,
                self.port,
                self.local,
                self.lease,
                DESCRIPTION,
            )
            .await
    }

    pub async fn remove(self) {
        let _ = self
            .gateway
            .remove_port(PortMappingProtocol::UDP, self.port)
            .await;
    }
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
    let mut mapping = Mapping {
        gateway,
        local,
        port,
        lease: LEASE_SECONDS,
    };
    let mut result = mapping.renew().await;
    if matches!(result, Err(AddPortError::OnlyPermanentLeasesSupported)) {
        mapping.lease = 0;
        result = mapping.renew().await;
    }
    match result {
        Ok(()) => (
            Report {
                port,
                lan_ip,
                public_ip: wan_ip,
                state: PortState::Opened,
            },
            Some(mapping),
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

/// The local address the OS would use to reach `target` (or the internet).
/// Connecting a UDP socket sends nothing; it only consults the routing table.
fn lan_ip_towards(target: Option<SocketAddr>) -> Option<IpAddr> {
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
}
