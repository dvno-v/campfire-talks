//! Opening a UDP port with PCP (RFC 6887) or its predecessor NAT-PMP
//! (RFC 6886), for routers that do not speak UPnP.
//!
//! Both protocols are one small UDP request to port 5351 of the default
//! gateway and one reply. PCP is tried first. A router that only speaks
//! NAT-PMP answers a PCP request with "unsupported version", and one that
//! ignores PCP is asked with NAT-PMP once the PCP retries run out. A mapping
//! is renewed and removed with the protocol that created it.

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::Instant;

/// The port both protocols use on the gateway.
pub const PORT: u16 = 5351;

/// RFC 6886 retransmission: wait 250 ms for a reply, then double the wait
/// on every retry. Three tries give up after 1.75 s; a router on the local
/// network answers in milliseconds. PCP's own schedule starts at 3 s, which
/// is meant for servers further away, so both protocols use this one.
const FIRST_WAIT: Duration = Duration::from_millis(250);
const TRIES: u32 = 3;
/// Deleting is advisory, since the lease runs out anyway (RFC 6886 3.1).
const DELETE_TRIES: u32 = 2;

const NATPMP_VERSION: u8 = 0;
const NATPMP_OP_EXTERNAL: u8 = 0;
const NATPMP_OP_MAP_UDP: u8 = 1;
const NATPMP_RESPONSE: u8 = 128;

const PCP_VERSION: u8 = 2;
const PCP_OP_MAP: u8 = 1;
const PCP_RESPONSE: u8 = 0x80;
const PCP_UNSUPP_VERSION: u8 = 1;
const PCP_HEADER_LEN: usize = 24;
const PCP_MAP_LEN: usize = 60;
const PCP_MAX_LEN: usize = 1100;
const IPPROTO_UDP: u8 = 17;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Pcp,
    NatPmp,
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Protocol::Pcp => "PCP",
            Protocol::NatPmp => "NAT-PMP",
        })
    }
}

#[derive(Debug)]
pub enum Error {
    /// Nothing answered on the gateway's port 5351.
    NoAnswer,
    /// The gateway answered with an error result code.
    Refused { protocol: Protocol, code: u16 },
    /// The request could not be sent.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoAnswer => f.write_str("the router didn't answer"),
            Error::Refused { protocol, code } => {
                write!(f, "{} ({protocol})", describe(*protocol, *code))
            }
            Error::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

fn describe(protocol: Protocol, code: u16) -> String {
    use Protocol::{NatPmp, Pcp};
    let text = match (protocol, code) {
        (_, 1) => "it doesn't support this protocol version",
        (_, 2) => "port mapping is switched off or not allowed",
        (NatPmp, 3) | (Pcp, 7) => "it isn't connected to the internet",
        (NatPmp, 4) | (Pcp, 8) => "it has no room for more port mappings",
        (NatPmp, 5) | (Pcp, 4) => "it doesn't support port mapping requests",
        (Pcp, 3 | 6) => "it couldn't read the request",
        (Pcp, 5) => "it doesn't support an option in the request",
        (Pcp, 9) => "it doesn't map UDP ports",
        (Pcp, 10) => "this computer has used up its share of port mappings",
        (Pcp, 12) => "there is another router between it and this computer",
        _ => return format!("error code {code}"),
    };
    text.into()
}

/// The IPv4 default gateway, where both protocols send their requests.
///
/// On Linux this is the default route in `/proc/net/route`. Other systems
/// have no such file, so the gateway is guessed as address .1 of this
/// computer's network (192.168.1.1 for 192.168.1.20), which is what most
/// home routers use. A wrong guess only means that nothing answers.
pub fn default_gateway() -> Option<Ipv4Addr> {
    known_gateway().or_else(|| guess_gateway(crate::network::lan_ip_towards(None)?))
}

/// The default gateway, only when the system says which it is rather than
/// it being guessed: from the routing table on Linux, `None` elsewhere.
pub fn known_gateway() -> Option<Ipv4Addr> {
    routing_table_gateway()
}

#[cfg(target_os = "linux")]
fn routing_table_gateway() -> Option<Ipv4Addr> {
    parse_route_table(&std::fs::read_to_string("/proc/net/route").ok()?)
}

#[cfg(not(target_os = "linux"))]
fn routing_table_gateway() -> Option<Ipv4Addr> {
    None
}

/// The gateway of the default route with the lowest metric, from the text of
/// `/proc/net/route`. Addresses there are hexadecimal numbers whose bytes
/// are in network order in memory.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_route_table(table: &str) -> Option<Ipv4Addr> {
    const RTF_UP: u32 = 0x1;
    const RTF_GATEWAY: u32 = 0x2;
    let hex = |field: &str| u32::from_str_radix(field, 16).ok();
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [_, destination, gateway, flags, _, _, metric, mask, ..] = fields.as_slice() else {
                return None;
            };
            let up_via_gateway = hex(flags)? & (RTF_UP | RTF_GATEWAY) == RTF_UP | RTF_GATEWAY;
            let default = hex(destination)? == 0 && hex(mask)? == 0;
            let gateway = Ipv4Addr::from(hex(gateway)?.to_ne_bytes());
            let metric: u32 = metric.parse().ok()?;
            (up_via_gateway && default && !gateway.is_unspecified()).then_some((metric, gateway))
        })
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, gateway)| gateway)
}

fn guess_gateway(lan: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V4(lan) = lan else {
        return None;
    };
    let [a, b, c, d] = lan.octets();
    (lan.is_private() && d != 1).then(|| Ipv4Addr::new(a, b, c, 1))
}

/// A UDP port mapping made with PCP or NAT-PMP.
#[derive(Debug)]
pub struct PortMapping {
    gateway: SocketAddr,
    protocol: Protocol,
    /// PCP's mapping nonce: only requests with the same nonce may renew or
    /// delete the mapping.
    nonce: [u8; 12],
    /// The lifetime to ask for when renewing.
    requested: u32,
    internal: SocketAddr,
    external_ip: Option<IpAddr>,
    external_port: u16,
    lifetime: u32,
}

/// Map UDP `port` on the router at `gateway` (its address and port 5351) to
/// the same port on this computer for `lifetime` seconds, asking for the
/// same external port. The router may grant a different port or lifetime;
/// the result says what it granted.
pub async fn map_udp(gateway: SocketAddr, port: u16, lifetime: u32) -> Result<PortMapping, Error> {
    let mut nonce = [0; 12];
    getrandom::fill(&mut nonce).map_err(|error| Error::Io(io::Error::other(error)))?;
    let mut mapping = PortMapping {
        gateway,
        protocol: Protocol::Pcp,
        nonce,
        requested: lifetime,
        internal: SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port),
        external_ip: None,
        external_port: port,
        lifetime: 0,
    };
    match mapping.pcp(lifetime, TRIES).await {
        Ok(PcpOutcome::Done) => return Ok(mapping),
        Ok(PcpOutcome::NotSpoken) | Err(Error::NoAnswer) => {}
        Err(error) => return Err(error),
    }
    mapping.protocol = Protocol::NatPmp;
    mapping.natpmp_external_address().await?;
    mapping.natpmp(lifetime, TRIES).await?;
    Ok(mapping)
}

enum PcpOutcome {
    Done,
    /// The gateway answered in another version, usually NAT-PMP's.
    NotSpoken,
}

impl PortMapping {
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// The address on this computer the router forwards to.
    pub fn internal_ip(&self) -> IpAddr {
        self.internal.ip()
    }

    pub fn internal_port(&self) -> u16 {
        self.internal.port()
    }

    /// The router's internet address, if it said.
    pub fn external_ip(&self) -> Option<IpAddr> {
        self.external_ip
    }

    pub fn external_port(&self) -> u16 {
        self.external_port
    }

    /// Seconds the router granted at the last request.
    pub fn lifetime(&self) -> u32 {
        self.lifetime
    }

    /// Ask for the mapping again, suggesting the external port and address
    /// the router gave last time, so a router that restarted in between
    /// recreates the same mapping.
    pub async fn renew(&mut self) -> Result<(), Error> {
        match self.protocol {
            Protocol::Pcp => match self.pcp(self.requested, TRIES).await? {
                PcpOutcome::Done => Ok(()),
                PcpOutcome::NotSpoken => Err(Error::Refused {
                    protocol: Protocol::Pcp,
                    code: PCP_UNSUPP_VERSION.into(),
                }),
            },
            Protocol::NatPmp => self.natpmp(self.requested, TRIES).await,
        }
    }

    /// Ask the router for its internet address again. A PCP reply carries
    /// it already; NAT-PMP needs a request of its own.
    pub async fn refresh_external_ip(&mut self) -> Result<(), Error> {
        match self.protocol {
            Protocol::Pcp => Ok(()),
            Protocol::NatPmp => self.natpmp_external_address().await,
        }
    }

    /// Ask the router to delete the mapping (a request with lifetime 0).
    pub async fn remove(mut self) -> Result<(), Error> {
        match self.protocol {
            Protocol::Pcp => self.pcp(0, DELETE_TRIES).await.map(drop),
            Protocol::NatPmp => self.natpmp(0, DELETE_TRIES).await,
        }
    }

    /// Send a PCP MAP request and apply what the router granted.
    async fn pcp(&mut self, lifetime: u32, tries: u32) -> Result<PcpOutcome, Error> {
        let link = Link::open(self.gateway).await?;
        let client = link.local_ip()?;
        let any: IpAddr = match client {
            IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
            IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
        };
        // A deletion must suggest nothing (RFC 6887 15.1).
        let (port, ip) = if lifetime == 0 {
            (0, any)
        } else {
            (self.external_port, self.external_ip.unwrap_or(any))
        };
        let (nonce, internal_port) = (self.nonce, self.internal.port());
        let request = pcp_map_request(lifetime, client, &nonce, internal_port, port, ip);
        let reply = link
            .ask(&request, tries, |packet| {
                parse_pcp_map_reply(packet, &nonce, internal_port)
            })
            .await?;
        match reply {
            PcpReply::Unsupported => Ok(PcpOutcome::NotSpoken),
            PcpReply::Failed(code) => Err(Error::Refused {
                protocol: Protocol::Pcp,
                code: code.into(),
            }),
            PcpReply::Mapped {
                lifetime,
                external_port,
                external_ip,
            } => {
                self.internal.set_ip(client);
                self.lifetime = lifetime;
                self.external_port = external_port;
                self.external_ip = Some(external_ip).filter(|ip| !ip.is_unspecified());
                Ok(PcpOutcome::Done)
            }
        }
    }

    async fn natpmp_external_address(&mut self) -> Result<(), Error> {
        let link = Link::open(self.gateway).await?;
        let ip = link
            .ask(&natpmp_external_request(), TRIES, parse_natpmp_external)
            .await?
            .map_err(|code| Error::Refused {
                protocol: Protocol::NatPmp,
                code,
            })?;
        self.external_ip = Some(IpAddr::V4(ip)).filter(|ip| !ip.is_unspecified());
        Ok(())
    }

    /// Send a NAT-PMP UDP mapping request and apply what the router granted.
    async fn natpmp(&mut self, lifetime: u32, tries: u32) -> Result<(), Error> {
        let link = Link::open(self.gateway).await?;
        let internal_port = self.internal.port();
        // A deletion must suggest port 0 (RFC 6886 3.4).
        let suggested = if lifetime == 0 { 0 } else { self.external_port };
        let request = natpmp_map_request(internal_port, suggested, lifetime);
        let granted = link
            .ask(&request, tries, |packet| {
                parse_natpmp_map(packet, internal_port)
            })
            .await?
            .map_err(|code| Error::Refused {
                protocol: Protocol::NatPmp,
                code,
            })?;
        self.internal.set_ip(link.local_ip()?);
        self.external_port = granted.external_port;
        self.lifetime = granted.lifetime;
        Ok(())
    }
}

/// A UDP socket connected to the gateway. Connecting makes the system drop
/// datagrams from any other address, which both RFCs require of clients.
struct Link {
    socket: UdpSocket,
}

impl Link {
    async fn open(gateway: SocketAddr) -> Result<Self, Error> {
        let any: SocketAddr = if gateway.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let socket = UdpSocket::bind(any).await.map_err(Error::Io)?;
        socket.connect(gateway).await.map_err(Error::Io)?;
        Ok(Self { socket })
    }

    /// The address this computer sends from, which the router maps to.
    fn local_ip(&self) -> Result<IpAddr, Error> {
        Ok(self.socket.local_addr().map_err(Error::Io)?.ip())
    }

    /// Send `request` until `parse` accepts a reply or the tries run out.
    /// Replies it does not accept are ignored.
    async fn ask<T>(
        &self,
        request: &[u8],
        tries: u32,
        mut parse: impl FnMut(&[u8]) -> Option<T>,
    ) -> Result<T, Error> {
        // One byte more than PCP allows, to notice oversized replies.
        let mut buffer = [0; PCP_MAX_LEN + 1];
        let mut wait = FIRST_WAIT;
        for _ in 0..tries {
            self.socket.send(request).await.map_err(io_error)?;
            let deadline = Instant::now() + wait;
            while let Ok(received) =
                tokio::time::timeout_at(deadline, self.socket.recv(&mut buffer)).await
            {
                let length = received.map_err(io_error)?;
                if let Some(reply) = parse(&buffer[..length]) {
                    return Ok(reply);
                }
            }
            wait *= 2;
        }
        Err(Error::NoAnswer)
    }
}

/// A closed port on the gateway comes back as an ICMP "port unreachable",
/// which the system reports on the socket: nothing listens there.
fn io_error(error: io::Error) -> Error {
    match error.kind() {
        io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset => Error::NoAnswer,
        _ => Error::Io(error),
    }
}

fn be16(packet: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([packet[at], packet[at + 1]])
}

fn be32(packet: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([packet[at], packet[at + 1], packet[at + 2], packet[at + 3]])
}

// NAT-PMP packets (RFC 6886 sections 3.2 and 3.3).

fn natpmp_external_request() -> [u8; 2] {
    [NATPMP_VERSION, NATPMP_OP_EXTERNAL]
}

fn natpmp_map_request(internal_port: u16, suggested_port: u16, lifetime: u32) -> [u8; 12] {
    let mut packet = [0; 12];
    packet[0] = NATPMP_VERSION;
    packet[1] = NATPMP_OP_MAP_UDP;
    // Bytes 2 and 3 are reserved.
    packet[4..6].copy_from_slice(&internal_port.to_be_bytes());
    packet[6..8].copy_from_slice(&suggested_port.to_be_bytes());
    packet[8..12].copy_from_slice(&lifetime.to_be_bytes());
    packet
}

/// The external address, or the result code if the router refused. `None`
/// for anything that is not a reply to this request.
fn parse_natpmp_external(packet: &[u8]) -> Option<Result<Ipv4Addr, u16>> {
    if packet.len() < 4
        || packet[0] != NATPMP_VERSION
        || packet[1] != NATPMP_RESPONSE + NATPMP_OP_EXTERNAL
    {
        return None;
    }
    let code = be16(packet, 2);
    if code != 0 {
        return Some(Err(code));
    }
    let address: [u8; 4] = packet.get(8..12)?.try_into().ok()?;
    Some(Ok(Ipv4Addr::from(address)))
}

#[derive(Debug, PartialEq, Eq)]
struct NatPmpGranted {
    external_port: u16,
    lifetime: u32,
}

fn parse_natpmp_map(packet: &[u8], internal_port: u16) -> Option<Result<NatPmpGranted, u16>> {
    if packet.len() < 4
        || packet[0] != NATPMP_VERSION
        || packet[1] != NATPMP_RESPONSE + NATPMP_OP_MAP_UDP
    {
        return None;
    }
    let code = be16(packet, 2);
    if packet.len() < 16 {
        return (code != 0).then_some(Err(code));
    }
    if be16(packet, 8) != internal_port {
        return None;
    }
    if code != 0 {
        return Some(Err(code));
    }
    Some(Ok(NatPmpGranted {
        external_port: be16(packet, 10),
        lifetime: be32(packet, 12),
    }))
}

// PCP packets (RFC 6887 sections 7 and 11.1).

/// PCP carries every address in 16 bytes; IPv4 as an IPv4-mapped IPv6
/// address, so 0.0.0.0 is `::ffff:0:0` (section 5).
fn pcp_address(ip: IpAddr) -> [u8; 16] {
    match ip {
        IpAddr::V4(ip) => ip.to_ipv6_mapped().octets(),
        IpAddr::V6(ip) => ip.octets(),
    }
}

fn pcp_map_request(
    lifetime: u32,
    client: IpAddr,
    nonce: &[u8; 12],
    internal_port: u16,
    suggested_port: u16,
    suggested_ip: IpAddr,
) -> [u8; PCP_MAP_LEN] {
    let mut packet = [0; PCP_MAP_LEN];
    packet[0] = PCP_VERSION;
    packet[1] = PCP_OP_MAP; // R bit clear: a request.
    // Bytes 2 and 3 are reserved.
    packet[4..8].copy_from_slice(&lifetime.to_be_bytes());
    packet[8..24].copy_from_slice(&pcp_address(client));
    packet[24..36].copy_from_slice(nonce);
    packet[36] = IPPROTO_UDP;
    // Bytes 37 to 39 are reserved.
    packet[40..42].copy_from_slice(&internal_port.to_be_bytes());
    packet[42..44].copy_from_slice(&suggested_port.to_be_bytes());
    packet[44..60].copy_from_slice(&pcp_address(suggested_ip));
    packet
}

#[derive(Debug, PartialEq, Eq)]
enum PcpReply {
    Mapped {
        lifetime: u32,
        external_port: u16,
        external_ip: IpAddr,
    },
    Failed(u8),
    /// The router answered in another protocol version: version 0 is
    /// NAT-PMP (RFC 6887 section 9 and appendix A).
    Unsupported,
}

fn parse_pcp_map_reply(packet: &[u8], nonce: &[u8; 12], internal_port: u16) -> Option<PcpReply> {
    if packet.len() < 4 {
        return None;
    }
    // Checked before the R bit: NAT-PMP's "unsupported version" reply has
    // opcode 0, which leaves that bit clear.
    if packet[0] != PCP_VERSION {
        return Some(PcpReply::Unsupported);
    }
    if packet[1] & PCP_RESPONSE == 0 {
        return None;
    }
    if packet[3] == PCP_UNSUPP_VERSION {
        return Some(PcpReply::Unsupported);
    }
    if packet[1] & !PCP_RESPONSE != PCP_OP_MAP
        || packet.len() < PCP_HEADER_LEN
        || packet.len() > PCP_MAX_LEN
        || !packet.len().is_multiple_of(4)
    {
        return None;
    }
    let code = packet[3];
    if packet.len() < PCP_MAP_LEN {
        return (code != 0).then_some(PcpReply::Failed(code));
    }
    if packet[24..36] != nonce[..] || packet[36] != IPPROTO_UDP || be16(packet, 40) != internal_port
    {
        return None;
    }
    if code != 0 {
        return Some(PcpReply::Failed(code));
    }
    let external: [u8; 16] = packet[44..60].try_into().ok()?;
    let external = Ipv6Addr::from(external);
    Some(PcpReply::Mapped {
        lifetime: be32(packet, 4),
        external_port: be16(packet, 42),
        external_ip: external
            .to_ipv4_mapped()
            .map_or(IpAddr::V6(external), IpAddr::V4),
    })
}

/// A pretend router on 127.0.0.1 that answers PCP and NAT-PMP, for tests.
#[cfg(test)]
pub(crate) mod fake {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{Arc, Mutex};

    use tokio::net::UdpSocket;
    use tokio::task::JoinHandle;

    const EPOCH: u32 = 1000;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Speaks {
        /// PCP only.
        Pcp,
        /// NAT-PMP, and PCP requests get NAT-PMP's "unsupported version".
        NatPmp,
        /// NAT-PMP, and PCP requests get no answer at all.
        NatPmpIgnoringPcp,
        /// Nothing: every request goes unanswered.
        Nothing,
    }

    #[derive(Debug, Clone, Copy)]
    pub(crate) struct Router {
        pub speaks: Speaks,
        pub external_ip: Ipv4Addr,
        /// Added to the internal port to give the external port.
        pub port_offset: u16,
        /// The longest lifetime it grants.
        pub max_lifetime: u32,
        /// Refuse every mapping with this result code.
        pub refuse: Option<u8>,
    }

    impl Default for Router {
        fn default() -> Self {
            Self {
                speaks: Speaks::Pcp,
                external_ip: Ipv4Addr::new(203, 0, 114, 7),
                port_offset: 0,
                max_lifetime: u32::MAX,
                refuse: None,
            }
        }
    }

    pub(crate) struct FakeGateway {
        pub addr: SocketAddr,
        requests: Arc<Mutex<Vec<Vec<u8>>>>,
        task: JoinHandle<()>,
    }

    impl FakeGateway {
        pub async fn start(router: Router) -> Self {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let addr = socket.local_addr().unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let log = requests.clone();
            let task = tokio::spawn(async move {
                let mut buffer = [0; 2048];
                loop {
                    let Ok((length, from)) = socket.recv_from(&mut buffer).await else {
                        continue;
                    };
                    let request = buffer[..length].to_vec();
                    log.lock().unwrap().push(request.clone());
                    if let Some(reply) = answer(&router, &request, from) {
                        let _ = socket.send_to(&reply, from).await;
                    }
                }
            });
            Self {
                addr,
                requests,
                task,
            }
        }

        /// Every packet received so far, retransmissions included.
        pub fn requests(&self) -> Vec<Vec<u8>> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for FakeGateway {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// An address nothing listens on, so requests to it are refused at once.
    pub(crate) fn closed_port() -> SocketAddr {
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.local_addr().unwrap()
    }

    fn be16(packet: &[u8], at: usize) -> u16 {
        u16::from_be_bytes([packet[at], packet[at + 1]])
    }

    fn be32(packet: &[u8], at: usize) -> u32 {
        u32::from_be_bytes(packet[at..at + 4].try_into().unwrap())
    }

    fn answer(router: &Router, request: &[u8], from: SocketAddr) -> Option<Vec<u8>> {
        match (*request.first()?, router.speaks) {
            (2, Speaks::Pcp) => Some(answer_pcp(router, request, from)),
            // RFC 6886 3.5: version 0, opcode 0, result code 1, epoch.
            (2, Speaks::NatPmp) => {
                let mut reply = vec![0, 0, 0, 1];
                reply.extend(EPOCH.to_be_bytes());
                Some(reply)
            }
            (0, Speaks::NatPmp | Speaks::NatPmpIgnoringPcp) => answer_natpmp(router, request),
            _ => None,
        }
    }

    fn answer_pcp(router: &Router, request: &[u8], from: SocketAddr) -> Vec<u8> {
        assert_eq!(request.len(), 60, "MAP request length");
        assert_eq!(request[1], 1, "MAP opcode with the R bit clear");
        let lifetime = be32(request, 4);
        let internal_port = be16(request, 40);
        let source = match from.ip() {
            IpAddr::V4(ip) => ip.to_ipv6_mapped(),
            IpAddr::V6(ip) => ip,
        };
        let code = if request[8..24] != source.octets() {
            12 // ADDRESS_MISMATCH
        } else {
            router.refuse.unwrap_or(0)
        };
        let (granted, port, ip) = if code != 0 || lifetime == 0 {
            // Errors and deletions copy the suggestions back.
            (0, be16(request, 42), request[44..60].to_vec())
        } else {
            (
                lifetime.min(router.max_lifetime),
                internal_port + router.port_offset,
                router.external_ip.to_ipv6_mapped().octets().to_vec(),
            )
        };
        let mut reply = vec![2, 0x81, 0, code];
        reply.extend(granted.to_be_bytes());
        reply.extend(EPOCH.to_be_bytes());
        reply.extend([0; 12]);
        reply.extend(&request[24..40]); // nonce, protocol, reserved
        reply.extend(internal_port.to_be_bytes());
        reply.extend(port.to_be_bytes());
        reply.extend(ip);
        reply
    }

    fn answer_natpmp(router: &Router, request: &[u8]) -> Option<Vec<u8>> {
        let code = u16::from(router.refuse.unwrap_or(0));
        let mut reply = vec![0, 128 + request[1]];
        reply.extend(code.to_be_bytes());
        reply.extend(EPOCH.to_be_bytes());
        match request[1] {
            0 => {
                assert_eq!(request.len(), 2, "external address request length");
                reply.extend(router.external_ip.octets());
            }
            1 => {
                assert_eq!(request.len(), 12, "mapping request length");
                let internal_port = be16(request, 4);
                let lifetime = be32(request, 8);
                let (port, granted) = if code != 0 || lifetime == 0 {
                    (0, 0)
                } else {
                    (
                        internal_port + router.port_offset,
                        lifetime.min(router.max_lifetime),
                    )
                };
                reply.extend(internal_port.to_be_bytes());
                reply.extend(port.to_be_bytes());
                reply.extend(granted.to_be_bytes());
            }
            _ => return None,
        }
        Some(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{FakeGateway, Router, Speaks, closed_port};
    use super::*;

    const NONCE: [u8; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    // 7443 = 0x1d13, 7444 = 0x1d14, 3600 = 0x0e10, 1000 = 0x03e8.

    #[test]
    fn encodes_natpmp_requests() {
        assert_eq!(natpmp_external_request(), [0, 0]);
        assert_eq!(
            natpmp_map_request(7443, 7443, 3600),
            [0, 1, 0, 0, 0x1d, 0x13, 0x1d, 0x13, 0, 0, 0x0e, 0x10]
        );
        // Deleting: suggested port and lifetime zero.
        assert_eq!(
            natpmp_map_request(7443, 0, 0),
            [0, 1, 0, 0, 0x1d, 0x13, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn decodes_natpmp_external_address_replies() {
        let reply = [0, 128, 0, 0, 0, 0, 0x03, 0xe8, 203, 0, 114, 7];
        assert_eq!(
            parse_natpmp_external(&reply),
            Some(Ok(Ipv4Addr::new(203, 0, 114, 7)))
        );
        let refused = [0, 128, 0, 3, 0, 0, 0x03, 0xe8, 0, 0, 0, 0];
        assert_eq!(parse_natpmp_external(&refused), Some(Err(3)));
        // A mapping reply, a truncated reply, and a PCP packet are not answers.
        assert_eq!(parse_natpmp_external(&[0, 129, 0, 0, 0, 0, 0, 0]), None);
        assert_eq!(parse_natpmp_external(&[0, 128, 0, 0, 0, 0, 0, 0]), None);
        assert_eq!(parse_natpmp_external(&[2, 128, 0, 0]), None);
    }

    #[test]
    fn decodes_natpmp_mapping_replies() {
        let reply = [
            0, 129, 0, 0, 0, 0, 0x03, 0xe8, 0x1d, 0x13, 0x1d, 0x14, 0, 0, 0x0e, 0x10,
        ];
        assert_eq!(
            parse_natpmp_map(&reply, 7443),
            Some(Ok(NatPmpGranted {
                external_port: 7444,
                lifetime: 3600
            }))
        );
        // A reply about another internal port is not ours.
        assert_eq!(parse_natpmp_map(&reply, 7000), None);
        let refused = [0, 129, 0, 2, 0, 0, 0x03, 0xe8, 0x1d, 0x13, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_natpmp_map(&refused, 7443), Some(Err(2)));
        // TCP mapping replies (opcode 130) are not ours either.
        let mut tcp = reply;
        tcp[1] = 130;
        assert_eq!(parse_natpmp_map(&tcp, 7443), None);
    }

    #[test]
    fn encodes_pcp_map_requests() {
        let request = pcp_map_request(
            3600,
            "192.168.1.20".parse().unwrap(),
            &NONCE,
            7443,
            7443,
            Ipv4Addr::UNSPECIFIED.into(),
        );
        #[rustfmt::skip]
        let expected = [
            2, 1, 0, 0,                                         // version, R=0 + MAP, reserved
            0, 0, 0x0e, 0x10,                                   // requested lifetime
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 192, 168, 1, 20, // client address
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,              // mapping nonce
            17, 0, 0, 0,                                        // UDP, reserved
            0x1d, 0x13, 0x1d, 0x13,                             // internal, suggested port
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0, 0, // suggested address
        ];
        assert_eq!(request, expected);

        let renewal = pcp_map_request(
            3600,
            "192.168.1.20".parse().unwrap(),
            &NONCE,
            7443,
            7443,
            "203.0.114.7".parse().unwrap(),
        );
        assert_eq!(
            renewal[44..],
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 203, 0, 114, 7]
        );

        let ipv6 = pcp_map_request(
            0,
            "2001:db8::5".parse().unwrap(),
            &NONCE,
            7443,
            0,
            Ipv6Addr::UNSPECIFIED.into(),
        );
        assert_eq!(ipv6[4..8], [0, 0, 0, 0]);
        assert_eq!(
            ipv6[8..24],
            [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5]
        );
        assert_eq!(ipv6[42..60], [0; 18]);
    }

    #[rustfmt::skip]
    fn pcp_reply(code: u8, nonce: [u8; 12], external: [u8; 16]) -> Vec<u8> {
        let mut reply = vec![
            2, 0x81, 0, code,           // version, R=1 + MAP, reserved, result code
            0, 0, 0x0e, 0x10,           // lifetime
            0, 0, 0x03, 0xe8,           // epoch
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // reserved
        ];
        reply.extend(nonce);
        reply.extend([17, 0, 0, 0, 0x1d, 0x13, 0x1d, 0x14]);
        reply.extend(external);
        reply
    }

    #[test]
    fn decodes_pcp_map_replies() {
        let mapped_v4 = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 203, 0, 114, 7];
        let reply = pcp_reply(0, NONCE, mapped_v4);
        assert_eq!(
            parse_pcp_map_reply(&reply, &NONCE, 7443),
            Some(PcpReply::Mapped {
                lifetime: 3600,
                external_port: 7444,
                external_ip: "203.0.114.7".parse().unwrap(),
            })
        );
        let ipv6 = pcp_reply(
            0,
            NONCE,
            "2001:db8::7".parse::<Ipv6Addr>().unwrap().octets(),
        );
        assert!(matches!(
            parse_pcp_map_reply(&ipv6, &NONCE, 7443),
            Some(PcpReply::Mapped {
                external_ip: IpAddr::V6(_),
                ..
            })
        ));
        assert_eq!(
            parse_pcp_map_reply(&pcp_reply(2, NONCE, mapped_v4), &NONCE, 7443),
            Some(PcpReply::Failed(2))
        );
    }

    #[test]
    fn ignores_pcp_replies_that_are_not_ours() {
        let mapped_v4 = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 203, 0, 114, 7];
        let reply = pcp_reply(0, NONCE, mapped_v4);
        assert_eq!(
            parse_pcp_map_reply(&reply, &[0; 12], 7443),
            None,
            "other nonce"
        );
        assert_eq!(
            parse_pcp_map_reply(&reply, &NONCE, 7000),
            None,
            "other port"
        );
        let mut request = reply.clone();
        request[1] = 0x01;
        assert_eq!(
            parse_pcp_map_reply(&request, &NONCE, 7443),
            None,
            "R bit clear"
        );
        let mut peer = reply.clone();
        peer[1] = 0x82;
        assert_eq!(
            parse_pcp_map_reply(&peer, &NONCE, 7443),
            None,
            "PEER opcode"
        );
        let mut tcp = reply.clone();
        tcp[36] = 6;
        assert_eq!(parse_pcp_map_reply(&tcp, &NONCE, 7443), None, "TCP");
        assert_eq!(
            parse_pcp_map_reply(&reply[..58], &NONCE, 7443),
            None,
            "not a multiple of 4"
        );
        assert_eq!(
            parse_pcp_map_reply(&reply[..20], &NONCE, 7443),
            None,
            "shorter than the header"
        );
    }

    #[test]
    fn recognises_routers_that_do_not_speak_pcp() {
        // RFC 6886 3.5 spells out opcode 0; some routers answer 128 instead.
        let natpmp = [0, 0, 0, 1, 0, 0, 0x03, 0xe8];
        assert_eq!(
            parse_pcp_map_reply(&natpmp, &NONCE, 7443),
            Some(PcpReply::Unsupported)
        );
        let natpmp = [0, 128, 0, 1, 0, 0, 0x03, 0xe8];
        assert_eq!(
            parse_pcp_map_reply(&natpmp, &NONCE, 7443),
            Some(PcpReply::Unsupported)
        );
        let mut unsupported = [0; 24];
        unsupported[..4].copy_from_slice(&[2, 0x81, 0, 1]);
        assert_eq!(
            parse_pcp_map_reply(&unsupported, &NONCE, 7443),
            Some(PcpReply::Unsupported)
        );
    }

    #[test]
    fn finds_the_default_gateway_in_the_routing_table() {
        let hex = |ip: [u8; 4]| format!("{:08X}", u32::from_ne_bytes(ip));
        let table = format!(
            "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
             wg0\t00000000\t00000000\t0001\t0\t0\t50\t00000000\t0\t0\t0\n\
             wlan0\t00000000\t{wifi}\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
             eth0\t00000000\t{wired}\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
             eth0\t{lan}\t00000000\t0001\t0\t0\t100\t{mask}\t0\t0\t0\n",
            wifi = hex([192, 168, 1, 1]),
            wired = hex([10, 0, 0, 1]),
            lan = hex([10, 0, 0, 0]),
            mask = hex([255, 255, 255, 0]),
        );
        assert_eq!(parse_route_table(&table), Some(Ipv4Addr::new(10, 0, 0, 1)));
        assert_eq!(parse_route_table("Iface\tDestination\n"), None);
    }

    #[test]
    fn guesses_the_gateway_from_a_private_address() {
        let guess = |ip: &str| guess_gateway(ip.parse().unwrap());
        assert_eq!(guess("192.168.1.20"), Some(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(guess("10.0.5.9"), Some(Ipv4Addr::new(10, 0, 5, 1)));
        assert_eq!(guess("192.168.1.1"), None);
        assert_eq!(guess("8.8.8.8"), None);
        assert_eq!(guess("fd00::5"), None);
    }

    /// The fields of a PCP MAP request the tests look at.
    fn pcp_fields(request: &[u8]) -> (u32, [u8; 12], u16, Ipv6Addr) {
        assert_eq!(request[0], 2, "PCP version");
        let lifetime = u32::from_be_bytes(request[4..8].try_into().unwrap());
        let nonce = request[24..36].try_into().unwrap();
        let port = u16::from_be_bytes([request[42], request[43]]);
        let ip = <[u8; 16]>::try_from(&request[44..60]).unwrap().into();
        (lifetime, nonce, port, ip)
    }

    #[tokio::test]
    async fn maps_renews_and_removes_with_pcp() {
        let gateway = FakeGateway::start(Router::default()).await;
        let mut mapping = map_udp(gateway.addr, 7443, 3600).await.unwrap();
        assert_eq!(mapping.protocol(), Protocol::Pcp);
        assert_eq!(mapping.internal_ip(), IpAddr::from(Ipv4Addr::LOCALHOST));
        assert_eq!(mapping.external_ip(), Some("203.0.114.7".parse().unwrap()));
        assert_eq!(mapping.external_port(), 7443);
        assert_eq!(mapping.lifetime(), 3600);
        mapping.renew().await.unwrap();
        mapping.remove().await.unwrap();

        let requests = gateway.requests();
        assert_eq!(requests.len(), 3);
        let (lifetime, nonce, port, ip) = pcp_fields(&requests[0]);
        assert_eq!((lifetime, port), (3600, 7443));
        assert_eq!(ip, Ipv4Addr::UNSPECIFIED.to_ipv6_mapped());
        // Renewing suggests what the router granted, with the same nonce.
        let renewal = pcp_fields(&requests[1]);
        assert_eq!(
            renewal,
            (
                3600,
                nonce,
                7443,
                "203.0.114.7".parse::<Ipv4Addr>().unwrap().to_ipv6_mapped()
            )
        );
        // Deleting is lifetime 0 with no suggestions.
        let deletion = pcp_fields(&requests[2]);
        assert_eq!(
            deletion,
            (0, nonce, 0, Ipv4Addr::UNSPECIFIED.to_ipv6_mapped())
        );
    }

    #[tokio::test]
    async fn falls_back_to_natpmp_on_unsupported_version() {
        let router = Router {
            speaks: Speaks::NatPmp,
            max_lifetime: 600,
            ..Router::default()
        };
        let gateway = FakeGateway::start(router).await;
        let mut mapping = map_udp(gateway.addr, 7443, 3600).await.unwrap();
        assert_eq!(mapping.protocol(), Protocol::NatPmp);
        assert_eq!(mapping.internal_ip(), IpAddr::from(Ipv4Addr::LOCALHOST));
        assert_eq!(mapping.external_ip(), Some("203.0.114.7".parse().unwrap()));
        assert_eq!(mapping.external_port(), 7443);
        assert_eq!(mapping.lifetime(), 600);
        mapping.renew().await.unwrap();
        mapping.remove().await.unwrap();

        let requests = gateway.requests();
        assert_eq!(requests.len(), 5, "{requests:?}");
        assert_eq!(requests[0][0], 2, "PCP first");
        assert_eq!(requests[1], natpmp_external_request());
        assert_eq!(requests[2], natpmp_map_request(7443, 7443, 3600));
        assert_eq!(requests[3], natpmp_map_request(7443, 7443, 3600));
        assert_eq!(requests[4], natpmp_map_request(7443, 0, 0));
    }

    #[tokio::test]
    async fn falls_back_to_natpmp_when_pcp_goes_unanswered() {
        let router = Router {
            speaks: Speaks::NatPmpIgnoringPcp,
            ..Router::default()
        };
        let gateway = FakeGateway::start(router).await;
        let started = Instant::now();
        let mapping = map_udp(gateway.addr, 7443, 3600).await.unwrap();
        // 250 + 500 + 1000 ms of waiting for PCP.
        assert!(started.elapsed() >= Duration::from_millis(1750));
        assert_eq!(mapping.protocol(), Protocol::NatPmp);
        mapping.remove().await.unwrap();

        let requests = gateway.requests();
        assert_eq!(requests.len(), 6, "{requests:?}");
        assert_eq!(requests[0], requests[1], "retransmissions are identical");
        assert_eq!(requests[0], requests[2]);
        assert_eq!(requests[0][0], 2);
        assert_eq!(requests[3], natpmp_external_request());
        assert_eq!(requests[4], natpmp_map_request(7443, 7443, 3600));
        assert_eq!(requests[5], natpmp_map_request(7443, 0, 0));
    }

    #[tokio::test]
    async fn a_pcp_refusal_is_final() {
        let router = Router {
            refuse: Some(2),
            ..Router::default()
        };
        let gateway = FakeGateway::start(router).await;
        let error = map_udp(gateway.addr, 7443, 3600).await.unwrap_err();
        assert!(matches!(
            error,
            Error::Refused {
                protocol: Protocol::Pcp,
                code: 2
            }
        ));
        assert_eq!(
            error.to_string(),
            "port mapping is switched off or not allowed (PCP)"
        );
        assert_eq!(gateway.requests().len(), 1, "no NAT-PMP after a PCP answer");
    }

    #[tokio::test]
    async fn reports_a_natpmp_refusal() {
        let router = Router {
            speaks: Speaks::NatPmp,
            refuse: Some(3),
            ..Router::default()
        };
        let gateway = FakeGateway::start(router).await;
        let error = map_udp(gateway.addr, 7443, 3600).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "it isn't connected to the internet (NAT-PMP)"
        );
    }

    #[tokio::test]
    async fn gives_up_when_nothing_answers() {
        let router = Router {
            speaks: Speaks::Nothing,
            ..Router::default()
        };
        let gateway = FakeGateway::start(router).await;
        let started = Instant::now();
        let error = map_udp(gateway.addr, 7443, 3600).await.unwrap_err();
        assert!(matches!(error, Error::NoAnswer));
        assert!(started.elapsed() < Duration::from_secs(5));
        let requests = gateway.requests();
        assert_eq!(requests.len(), 6, "three PCP tries, three NAT-PMP tries");
        assert_eq!(requests[3], natpmp_external_request());

        // A closed port is refused at once rather than waited out.
        let error = map_udp(closed_port(), 7443, 3600).await.unwrap_err();
        assert!(matches!(error, Error::NoAnswer));
    }
}
