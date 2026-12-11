// SPDX-License-Identifier: Apache-2.0
//! NeoNet (docs hardware/wifi.md W5, C10): the phone's IP stack, on smoltcp. A [`Stack`] is one interface: Wi-Fi's
//! Ethernet one (a DHCPv4 client, IPv4 only), or the cellular link's bare IP packets (IPv4 and IPv6, fixed addresses
//! from MODEMD), each with a DNS resolver and up to [`MAX_SOCKETS`] TCP, listening and UDP sockets. NEONET.EXE holds
//! one per interface ([`route`] picks one for a new socket, [`socket_id`] says which a socket is on), moves the
//! packets in and out through a `smoltcp::phy::Device` and calls [`Stack::poll`]; [`usage::Usage`] counts the
//! cellular data per month. Sans-I/O: the clock and the device are parameters, so the host tests run it on smoltcp's
//! loopback device.
#![no_std]

extern crate alloc;

#[cfg(feature = "client")]
pub mod client;
pub mod proto;
pub mod usage;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::net::{IpAddr, Ipv6Addr, SocketAddr};
use proto::{CellV4, CellV6, State, Status, Status6, err, family};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::Device;
use smoltcp::socket::{dhcpv4, dns, tcp, udp};
use smoltcp::time::{Duration, Instant};
use smoltcp::wire::{
    DnsQueryType, EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Cidr,
    Ipv6Cidr,
};

pub use smoltcp::socket::dns::QueryHandle;

/// Sockets (TCP, listening, UDP) open at once on one interface, over all clients. A web page opens dozens, and a
/// closed TCP socket keeps its slot until its close completes (up to CLOSE_LINGER_MS): 24 ran out on GitHub, 64 on BBC
/// News (Servo opens one HTTP/1.1 connection per parallel request to a host; WB7f). A TCP socket's buffers are 80 KB.
pub const MAX_SOCKETS: usize = 128;
/// Each TCP socket's receive and send buffer. The receive window caps a download at window / RTT: 8 KB gave ~57 KB/s
/// over LTE's ~140 ms (C10e). 2 interfaces x 64 sockets x 80 KB fit NEONET's 16 MB heap (exes.txt). shortcut: one size for every
/// socket, make it a CONNECT argument when a bulk transfer needs more.
const TCP_RX_BUF: usize = 64 * 1024;
const TCP_TX_BUF: usize = 16 * 1024;
/// A connect gives up after this, and so does an established socket whose data goes unacknowledged.
const TCP_TIMEOUT: Duration = Duration::from_secs(20);
/// A closing socket is aborted after this, if the peer never finishes the close.
const CLOSE_LINGER_MS: u64 = 30_000;
/// Each UDP socket's receive and send buffer, and how many datagrams each holds.
const UDP_BUF: usize = 4 * 1024;
const UDP_PACKETS: usize = 8;
/// The longest [`Stack::poll`] asks the caller to wait.
const MAX_DELAY_MS: u64 = 1000;
/// The lookup cache (WB9): names remembered at once, how long an address and a failure are kept. A page opens many
/// connections to a few hosts and each asks for the name again (BBC News: 17 lookups failed). shortcut: smoltcp hides
/// the records' TTLs, so one fixed time (Firefox's default); keep the TTL if we parse the answers ourselves.
const DNS_CACHE: usize = 256;
const DNS_OK_MS: u64 = 60_000;
const DNS_FAIL_MS: u64 = 30_000;
/// A query that failed sooner than this got an answer (NXDOMAIN, SERVFAIL, no address): it is asked once more, of the
/// next server. Later failures are timeouts, which smoltcp already took through every server.
const DNS_RETRY_MS: u64 = 5_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Tcp,
    /// A TCP socket listening on this port; [`Stack::accept`] hands its connection over and listens again.
    Listen(u16),
    /// A UDP socket bound to this port.
    Udp(u16),
}

struct Sock {
    handle: SocketHandle,
    kind: Kind,
    /// When the owner closed a TCP connection (ms); the socket is freed once the close finishes.
    closed_at: Option<u64>,
}

/// An IPv4 address and port (the 1.1 client API).
pub type Endpoint = ([u8; 4], u16);

/// The outcome of [`Stack::resolve`]: an address at once (the name was one), or a DNS query to poll.
pub enum Lookup {
    Ip(IpAddr),
    Query(Query),
}

/// A running name lookup: an A or AAAA query, and (for [`family::ANY`] on a link with both families) the AAAA query
/// to try when the A query finds nothing.
pub struct Query {
    handle: QueryHandle,
    /// the AAAA query after a failed A query
    then_aaaa: bool,
    /// the name and family asked (for the AAAA query, the retry and the cache)
    name: String,
    want: u8,
    kind: DnsQueryType,
    /// when the running query started (ms) and whether it was asked again already
    started: u64,
    retried: bool,
}

/// A lookup's answer, kept for a while ([`DNS_CACHE`]).
struct Cached {
    name: String,
    want: u8,
    answer: Result<IpAddr, i32>,
    until: u64,
}

/// One of NEONET's interfaces; a socket id says which ([`socket_id`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Iface {
    WiFi = 0,
    Cell = 1,
}

/// The id a client sees for socket `local` of `iface`'s stack: `0..2 * MAX_SOCKETS`.
pub const fn socket_id(iface: Iface, local: usize) -> usize {
    iface as usize * MAX_SOCKETS + local
}

/// A client's socket id as (interface, the stack's own id).
pub fn split_id(id: usize) -> Option<(Iface, usize)> {
    match id / MAX_SOCKETS {
        0 => Some((Iface::WiFi, id)),
        1 => Some((Iface::Cell, id - MAX_SOCKETS)),
        _ => None,
    }
}

/// The interface a new socket (or lookup) of `family` uses: Wi-Fi when it has such an address, else the cellular link
/// when it has one, else whichever exists (it answers `KErrNotReady` until it is up; listeners and UDP sockets open
/// anyway). Sockets never move: when their interface goes down they are aborted ([`Stack::link_down`]).
pub fn route(wifi: Option<&Stack>, cell: Option<&Stack>, family: u8) -> Option<Iface> {
    let has = |s: Option<&Stack>| s.is_some_and(|s| s.has(family));
    if has(wifi) {
        Some(Iface::WiFi)
    } else if has(cell) {
        Some(Iface::Cell)
    } else if wifi.is_some() {
        Some(Iface::WiFi)
    } else {
        cell.map(|_| Iface::Cell)
    }
}

pub struct Stack {
    iface: Interface,
    sockets: SocketSet<'static>,
    /// The DHCP client; `None` once [`Stack::set_static`] or [`Stack::set_link`] gave fixed addresses, and on a bare
    /// IP link.
    dhcp: Option<SocketHandle>,
    dns: SocketHandle,
    socks: Vec<Option<Sock>>,
    status: Status,
    status6: Status6,
    next_port: u16,
    /// What the interface was made with, to make it again for a new MTU ([`Stack::set_link`]).
    hw: HardwareAddress,
    seed: u64,
    mtu: usize,
    /// The DNS servers in the order smoltcp asks them (a retry moves the first to the end).
    dns_servers: Vec<IpAddress>,
    dns_cache: Vec<Cached>,
    /// The time of the last [`Stack::poll`] (ms).
    now_ms: u64,
}

impl Stack {
    /// A stack for an Ethernet interface with MAC `mac` (Wi-Fi: DHCP once [`Stack::link_up`]), or with `None` for a
    /// link of bare IP packets (the cellular one: [`Stack::set_link`] gives its addresses). `seed` should be random
    /// (TCP sequence numbers, DNS ids, ports).
    pub fn new<D: Device + ?Sized>(
        dev: &mut D,
        mac: Option<[u8; 6]>,
        seed: u64,
        now_ms: u64,
    ) -> Self {
        let hw = mac.map_or(HardwareAddress::Ip, |m| EthernetAddress(m).into());
        let iface = new_iface(dev, hw, seed, now_ms);
        let mut sockets = SocketSet::new(vec![]);
        let dhcp = mac.map(|_| sockets.add(dhcpv4::Socket::new()));
        let dns = sockets.add(dns::Socket::new(&[], vec![]));
        Self {
            iface,
            sockets,
            dhcp,
            dns,
            socks: (0..MAX_SOCKETS).map(|_| None).collect(),
            status: Status::default(),
            status6: Status6::default(),
            next_port: 49152 + (seed % 16384) as u16,
            hw,
            seed,
            mtu: dev.capabilities().max_transmission_unit,
            dns_servers: Vec::new(),
            dns_cache: Vec::new(),
            now_ms,
        }
    }

    /// The link came up: DHCP starts at the next poll (Wi-Fi).
    pub fn link_up(&mut self) {
        if self.status.state == State::Down {
            self.status.state = State::Configuring;
        }
    }

    /// The link went away: the lease and every TCP connection with it (listeners and UDP sockets stay).
    pub fn link_down(&mut self) {
        if let Some(dhcp) = self.dhcp {
            self.sockets.get_mut::<dhcpv4::Socket>(dhcp).reset();
        }
        self.deconfigure();
        for t in self.socks.iter().flatten().filter(|t| t.kind == Kind::Tcp) {
            self.sockets.get_mut::<tcp::Socket>(t.handle).abort();
        }
        self.status.state = State::Down;
    }

    /// A fixed address instead of DHCP (NEONET's loopback interface on a board without Wi-Fi, e.g. Syborg).
    pub fn set_static(&mut self, ip: [u8; 4], prefix: u8) {
        self.drop_dhcp();
        let v4 = CellV4 {
            ip,
            prefix,
            ..CellV4::default()
        };
        self.configure(Some(v4), None);
    }

    /// The cellular link is up with these addresses (MODEMD's CELL_LINK; no DHCP or SLAAC on it). `dev` carries the
    /// link's MTU: a new one remakes the interface (its sockets stay).
    pub fn set_link<D: Device + ?Sized>(
        &mut self,
        dev: &mut D,
        now_ms: u64,
        v4: Option<CellV4>,
        v6: Option<CellV6>,
    ) {
        self.drop_dhcp();
        let mtu = dev.capabilities().max_transmission_unit;
        if mtu != self.mtu {
            self.iface = new_iface(dev, self.hw, self.seed ^ now_ms, now_ms);
            self.mtu = mtu;
        }
        self.link_up();
        self.configure(v4, v6);
    }

    fn drop_dhcp(&mut self) {
        if let Some(dhcp) = self.dhcp.take() {
            self.sockets.remove(dhcp);
        }
    }

    /// The IPv4 state and lease (its `bearer` is NEONET's to fill in).
    pub fn status(&self) -> Status {
        self.status
    }

    /// The IPv6 address, if the link has one (only the cellular link).
    pub fn status6(&self) -> Status6 {
        self.status6
    }

    /// The link is up with an address of `family` ([`family::ANY`]: any).
    pub fn has(&self, family: u8) -> bool {
        self.status.state == State::Up
            && match family {
                family::V4 => self.status.ip != [0; 4],
                family::V6 => self.status6.up,
                _ => true,
            }
    }

    /// Move frames and timers: call it whenever frames may have arrived, and again within the returned ms.
    pub fn poll<D: Device + ?Sized>(&mut self, now_ms: u64, dev: &mut D) -> u64 {
        if self.status.state == State::Down {
            return MAX_DELAY_MS;
        }
        self.now_ms = now_ms;
        let now = Instant::from_millis(now_ms as i64);
        self.iface.poll(now, dev, &mut self.sockets);
        if let Some(dhcp) = self.dhcp {
            let lease = match self.sockets.get_mut::<dhcpv4::Socket>(dhcp).poll() {
                None => None,
                Some(dhcpv4::Event::Configured(c)) => Some(Some(CellV4 {
                    ip: c.address.address().octets(),
                    prefix: c.address.prefix_len(),
                    gateway: c.router.map_or([0; 4], |r| r.octets()),
                    dns: [0, 1].map(|i| c.dns_servers.get(i).map_or([0; 4], |d| d.octets())),
                })),
                Some(dhcpv4::Event::Deconfigured) => Some(None),
            };
            match lease {
                Some(Some(v4)) => self.configure(Some(v4), None),
                Some(None) => self.deconfigure(),
                None => {}
            }
        }
        self.reap(now_ms);
        self.iface
            .poll_delay(now, &self.sockets)
            .map_or(MAX_DELAY_MS, |d| d.total_millis().min(MAX_DELAY_MS))
    }

    /// Take these addresses (a family's `gateway` all-zero: none). On a bare IP link the next hop is never used, but
    /// smoltcp still wants a route, so one goes through our own address when no gateway was given.
    fn configure(&mut self, v4: Option<CellV4>, v6: Option<CellV6>) {
        self.iface.update_ip_addrs(|a| {
            a.clear();
            if let Some(v4) = v4 {
                let _ = a.push(IpCidr::Ipv4(Ipv4Cidr::new(v4.ip.into(), v4.prefix)));
            }
            if let Some(v6) = v6 {
                let _ = a.push(IpCidr::Ipv6(Ipv6Cidr::new(v6.ip.into(), v6.prefix)));
            }
        });
        let bare = self.hw == HardwareAddress::Ip;
        let routes = self.iface.routes_mut();
        routes.remove_default_ipv4_route();
        routes.remove_default_ipv6_route();
        if let Some(v4) = v4 {
            if v4.gateway != [0; 4] {
                let _ = routes.add_default_ipv4_route(v4.gateway.into());
            } else if bare {
                let _ = routes.add_default_ipv4_route(v4.ip.into());
            }
        }
        if let Some(v6) = v6 {
            let gw = if v6.gateway == [0; 16] {
                v6.ip
            } else {
                v6.gateway
            };
            let _ = routes.add_default_ipv6_route(gw.into());
        }
        // IPv4's DNS first, then the next server when one times out (dns-max-server-count-4: two of each family).
        // shortcut: no SLAAC (and so no IPv6) on Wi-Fi, add with smoltcp RA support.
        let v4_dns = v4
            .into_iter()
            .flat_map(|v| v.dns)
            .map(|d| IpAddress::from(Ipv4Address::from(d)));
        let v6_dns = v6
            .into_iter()
            .flat_map(|v| v.dns)
            .map(|d| IpAddress::from(Ipv6Addr::from(d)));
        self.dns_servers = v4_dns
            .chain(v6_dns)
            .filter(|a| !a.is_unspecified())
            .collect();
        self.sockets
            .get_mut::<dns::Socket>(self.dns)
            .update_servers(&self.dns_servers);
        self.dns_cache.clear(); // another network, other answers
        let v4 = v4.unwrap_or_default();
        self.status = Status {
            state: State::Up,
            ip: v4.ip,
            prefix: v4.prefix,
            gateway: v4.gateway,
            dns: v4.dns,
            ..Status::default() // the bearer is NEONET's to say (C10)
        };
        self.status6 = v6.map_or(Status6::default(), |v6| Status6 {
            up: true,
            ip: v6.ip,
            prefix: v6.prefix,
            gateway: v6.gateway,
            dns: v6.dns,
        });
    }

    fn deconfigure(&mut self) {
        self.iface.update_ip_addrs(|a| a.clear());
        self.iface.routes_mut().remove_default_ipv4_route();
        self.iface.routes_mut().remove_default_ipv6_route();
        self.sockets
            .get_mut::<dns::Socket>(self.dns)
            .update_servers(&[]);
        self.dns_servers.clear();
        self.dns_cache.clear();
        self.status = Status {
            state: if self.status.state == State::Down {
                State::Down
            } else {
                State::Configuring
            },
            ..Status::default()
        };
        self.status6 = Status6::default();
    }

    /// Free the sockets whose close finished (or lingered too long).
    fn reap(&mut self, now_ms: u64) {
        for slot in self.socks.iter_mut() {
            let Some(t) = slot else { continue };
            let Some(at) = t.closed_at else { continue };
            let s = self.sockets.get_mut::<tcp::Socket>(t.handle);
            if now_ms.saturating_sub(at) > CLOSE_LINGER_MS {
                s.abort();
            }
            if matches!(s.state(), tcp::State::Closed | tcp::State::TimeWait) {
                self.sockets.remove(t.handle);
                *slot = None;
            }
        }
    }

    /// Start resolving `name` (a host name or an address) to an address of `want` ([`family::ANY`]: IPv4 when the
    /// link has it and the name an A record, else IPv6). AAAA is only asked on a link with IPv6 (cellular), unless
    /// IPv6 is asked for.
    pub fn resolve(&mut self, name: &str, want: u8) -> Result<Lookup, i32> {
        if let Ok(ip) = name.parse::<IpAddr>() {
            return Ok(Lookup::Ip(ip));
        }
        if name.eq_ignore_ascii_case("localhost") {
            return Ok(Lookup::Ip([127, 0, 0, 1].into()));
        }
        if self.status.state != State::Up {
            return Err(err::NOT_READY);
        }
        let now = self.now_ms;
        self.dns_cache.retain(|c| c.until > now);
        if let Some(c) = self
            .dns_cache
            .iter()
            .find(|c| c.want == want && c.name.eq_ignore_ascii_case(name))
        {
            return c.answer.map(Lookup::Ip);
        }
        let (a, aaaa) = match want {
            family::V4 => (true, false),
            family::V6 => (false, true),
            _ => (self.has(family::V4), self.has(family::V6)),
        };
        let kind = if a {
            DnsQueryType::A
        } else {
            DnsQueryType::Aaaa
        };
        Ok(Lookup::Query(Query {
            handle: self.query(name, kind)?,
            then_aaaa: a && aaaa,
            name: String::from(name),
            want,
            kind,
            started: now,
            retried: false,
        }))
    }

    fn query(&mut self, name: &str, kind: DnsQueryType) -> Result<QueryHandle, i32> {
        let cx = self.iface.context();
        let dns = self.sockets.get_mut::<dns::Socket>(self.dns);
        match dns.start_query(cx, name, kind) {
            Ok(q) => Ok(q),
            Err(dns::StartQueryError::NoFreeSlot) => Err(err::IN_USE),
            Err(_) => Err(err::ARGUMENT),
        }
    }

    /// A query's result: `None` while it runs (a query that failed fast is asked once more, of the next server; an A
    /// query that found nothing may go on as an AAAA query). Polling a finished query again panics (smoltcp frees its
    /// slot).
    pub fn resolve_result(&mut self, q: &mut Query) -> Option<Result<IpAddr, i32>> {
        let r = match self
            .sockets
            .get_mut::<dns::Socket>(self.dns)
            .get_query_result(q.handle)
        {
            Err(dns::GetQueryResultError::Pending) => return None,
            Err(dns::GetQueryResultError::Failed) => Err(err::NOT_FOUND),
            Ok(addrs) => addrs.first().map(|&a| a.into()).ok_or(err::NOT_FOUND),
        };
        let fast = self.now_ms.saturating_sub(q.started) < DNS_RETRY_MS;
        if r.is_err() {
            let next = if !q.retried && fast {
                q.retried = true;
                self.next_dns_server();
                Some(q.kind)
            } else if q.then_aaaa {
                q.then_aaaa = false;
                Some(DnsQueryType::Aaaa)
            } else {
                None
            };
            if let Some(kind) = next {
                match self.query(&q.name, kind) {
                    Ok(h) => (q.handle, q.kind, q.started) = (h, kind, self.now_ms),
                    Err(e) => return Some(Err(e)),
                }
                return None;
            }
        }
        // a failure is kept only when it was an answer: a timeout may pass (a weak signal)
        if r.is_ok() || fast {
            if self.dns_cache.len() >= DNS_CACHE {
                self.dns_cache.remove(0); // the oldest
            }
            self.dns_cache.push(Cached {
                name: core::mem::take(&mut q.name),
                want: q.want,
                answer: r,
                until: self.now_ms + if r.is_ok() { DNS_OK_MS } else { DNS_FAIL_MS },
            });
        }
        Some(r)
    }

    /// The next query goes to the next server first (a retry after a fast failure). shortcut: smoltcp starts every
    /// query at its first server, so the order moves for the queries already running too.
    fn next_dns_server(&mut self) {
        if self.dns_servers.len() > 1 {
            self.dns_servers.rotate_left(1);
            self.sockets
                .get_mut::<dns::Socket>(self.dns)
                .update_servers(&self.dns_servers);
        }
    }

    /// Give up on a query (its client went away).
    pub fn resolve_cancel(&mut self, q: Query) {
        self.sockets
            .get_mut::<dns::Socket>(self.dns)
            .cancel_query(q.handle);
    }

    /// Open a TCP connection to `to`: its id at once; [`Stack::connected`] says when it is up.
    pub fn connect(&mut self, to: SocketAddr) -> Result<usize, i32> {
        // no address of that family here (IPv6 on Wi-Fi): not ready, as with no link, rather than a bad argument
        if !self.has(if to.is_ipv4() { family::V4 } else { family::V6 }) {
            return Err(err::NOT_READY);
        }
        let id = self.free()?;
        let mut s = new_tcp();
        let local = self.ephemeral_port();
        s.connect(self.iface.context(), to, local)
            .map_err(|_| err::ARGUMENT)?;
        self.put(id, s, Kind::Tcp);
        Ok(id)
    }

    fn free(&self) -> Result<usize, i32> {
        self.socks
            .iter()
            .position(Option::is_none)
            .ok_or(err::OVERFLOW)
    }

    fn put<S: smoltcp::socket::AnySocket<'static>>(&mut self, id: usize, s: S, kind: Kind) {
        self.socks[id] = Some(Sock {
            handle: self.sockets.add(s),
            kind,
            closed_at: None,
        });
    }

    fn ephemeral_port(&mut self) -> u16 {
        let p = self.next_port;
        self.next_port = if p == u16::MAX { 49152 } else { p + 1 };
        p
    }

    /// The open socket `id` of kind `kind`.
    fn handle(&self, id: usize, kind: fn(Kind) -> bool) -> Result<SocketHandle, i32> {
        match self.socks.get(id) {
            Some(Some(t)) if t.closed_at.is_none() && kind(t.kind) => Ok(t.handle),
            _ => Err(err::ARGUMENT),
        }
    }

    fn socket(&mut self, id: usize) -> Result<&mut tcp::Socket<'static>, i32> {
        let h = self.handle(id, |k| k == Kind::Tcp)?;
        Ok(self.sockets.get_mut::<tcp::Socket>(h))
    }

    /// Listen for TCP connections on `port` (any address): its id; [`Stack::accept`] takes each connection.
    pub fn listen(&mut self, port: u16) -> Result<usize, i32> {
        if port == 0 {
            return Err(err::ARGUMENT);
        }
        let in_use = self
            .socks
            .iter()
            .flatten()
            .any(|t| t.kind == Kind::Listen(port));
        if in_use {
            return Err(err::IN_USE);
        }
        let id = self.free()?;
        let mut s = new_tcp();
        s.listen(port).map_err(|_| err::ARGUMENT)?;
        self.put(id, s, Kind::Listen(port));
        Ok(id)
    }

    /// A connection to listener `id`: `None` until one is established; then its own id and the peer, and the
    /// listener listens again. shortcut: one connection waits at a time (smoltcp has no backlog), more listening
    /// sockets per port when a server needs them.
    pub fn accept(&mut self, id: usize) -> Option<Result<(usize, SocketAddr), i32>> {
        let h = match self.handle(id, |k| matches!(k, Kind::Listen(_))) {
            Ok(h) => h,
            Err(e) => return Some(Err(e)),
        };
        let Some(Kind::Listen(port)) = self.socks[id].as_ref().map(|t| t.kind) else {
            return Some(Err(err::ARGUMENT));
        };
        let s = self.sockets.get_mut::<tcp::Socket>(h);
        match s.state() {
            tcp::State::Listen | tcp::State::SynReceived => return None,
            tcp::State::Closed => {
                let _ = s.listen(port); // reset by the peer before we took it: listen on
                return None;
            }
            _ => {}
        }
        let peer = s.remote_endpoint().map(SocketAddr::from)?;
        let conn = match self.free() {
            Ok(c) => c,
            Err(e) => return Some(Err(e)),
        };
        self.socks[conn] = Some(Sock {
            handle: h,
            kind: Kind::Tcp,
            closed_at: None,
        });
        let mut next = new_tcp();
        if next.listen(port).is_err() {
            self.socks[id] = None;
            return Some(Err(err::GENERAL));
        }
        self.put(id, next, Kind::Listen(port));
        Some(Ok((conn, peer)))
    }

    /// A UDP socket bound to `port` (0: an ephemeral one): its id.
    pub fn udp_open(&mut self, port: u16) -> Result<usize, i32> {
        let id = self.free()?;
        let port = if port == 0 {
            self.ephemeral_port()
        } else {
            port
        };
        if self
            .socks
            .iter()
            .flatten()
            .any(|t| t.kind == Kind::Udp(port))
        {
            return Err(err::IN_USE); // smoltcp would bind it twice
        }
        let buf = || {
            udp::PacketBuffer::new(
                vec![udp::PacketMetadata::EMPTY; UDP_PACKETS],
                vec![0; UDP_BUF],
            )
        };
        let mut s = udp::Socket::new(buf(), buf());
        s.bind(port).map_err(|_| err::IN_USE)?;
        self.put(id, s, Kind::Udp(port));
        Ok(id)
    }

    /// Queue one datagram to `to`: its length, or 0 while the send buffer is full.
    pub fn send_to(&mut self, id: usize, to: SocketAddr, data: &[u8]) -> Result<usize, i32> {
        let h = self.handle(id, |k| matches!(k, Kind::Udp(_)))?;
        if self.status.state != State::Up {
            return Err(err::NOT_READY);
        }
        if data.len() > UDP_BUF {
            return Err(err::OVERFLOW);
        }
        match self.sockets.get_mut::<udp::Socket>(h).send_slice(data, to) {
            Ok(()) => Ok(data.len()),
            Err(udp::SendError::BufferFull) => Ok(0),
            Err(udp::SendError::Unaddressable) => Err(err::ARGUMENT),
        }
    }

    /// The next datagram into `buf`: `None` while none waits; its length and sender (`KErrOverflow` if `buf` was too
    /// small: the datagram is gone).
    pub fn recv_from(
        &mut self,
        id: usize,
        buf: &mut [u8],
    ) -> Option<Result<(usize, SocketAddr), i32>> {
        let h = match self.handle(id, |k| matches!(k, Kind::Udp(_))) {
            Ok(h) => h,
            Err(e) => return Some(Err(e)),
        };
        match self.sockets.get_mut::<udp::Socket>(h).recv_slice(buf) {
            Ok((n, meta)) => Some(Ok((n, meta.endpoint.into()))),
            Err(udp::RecvError::Exhausted) => None,
            Err(udp::RecvError::Truncated) => Some(Err(err::OVERFLOW)),
        }
    }

    /// `None` while connecting; then `Ok` once established, or the error it failed with.
    pub fn connected(&mut self, id: usize) -> Option<Result<(), i32>> {
        let s = match self.socket(id) {
            Ok(s) => s,
            Err(e) => return Some(Err(e)),
        };
        match s.state() {
            tcp::State::SynSent | tcp::State::SynReceived => None,
            tcp::State::Closed => Some(Err(err::COULD_NOT_CONNECT)),
            _ => Some(Ok(())),
        }
    }

    /// Queue `data`: the bytes taken, 0 if the send buffer is full.
    pub fn send(&mut self, id: usize, data: &[u8]) -> Result<usize, i32> {
        let s = self.socket(id)?;
        if !s.may_send() {
            return Err(err::DISCONNECTED);
        }
        s.send_slice(data).map_err(|_| err::DISCONNECTED)
    }

    /// Read into `buf`: `None` while nothing has arrived; `Some(Ok(0))` once the peer closed and all is read.
    pub fn recv(&mut self, id: usize, buf: &mut [u8]) -> Option<Result<usize, i32>> {
        let s = match self.socket(id) {
            Ok(s) => s,
            Err(e) => return Some(Err(e)),
        };
        if s.can_recv() {
            return Some(s.recv_slice(buf).map_err(|_| err::DISCONNECTED));
        }
        match s.state() {
            tcp::State::SynSent | tcp::State::SynReceived => None,
            _ if !s.may_recv() => Some(Ok(0)),
            _ => None,
        }
    }

    /// Close socket `id`; the id is no longer usable. A TCP connection sends its FIN after the queued data and goes
    /// once it closed; a listener or a UDP socket goes at once.
    pub fn close(&mut self, id: usize, now_ms: u64) {
        let Some(Some(t)) = self.socks.get_mut(id) else {
            return;
        };
        if t.kind != Kind::Tcp {
            self.sockets.remove(t.handle);
            self.socks[id] = None;
        } else if t.closed_at.is_none() {
            t.closed_at = Some(now_ms);
            self.sockets.get_mut::<tcp::Socket>(t.handle).close();
        }
    }
}

fn new_iface<D: Device + ?Sized>(
    dev: &mut D,
    hw: HardwareAddress,
    seed: u64,
    now_ms: u64,
) -> Interface {
    let mut config = Config::new(hw);
    config.random_seed = seed;
    Interface::new(config, dev, Instant::from_millis(now_ms as i64))
}

fn new_tcp() -> tcp::Socket<'static> {
    let mut s = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0; TCP_RX_BUF]),
        tcp::SocketBuffer::new(vec![0; TCP_TX_BUF]),
    );
    s.set_timeout(Some(TCP_TIMEOUT));
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use smoltcp::phy::{Loopback, Medium};

    const MAC: [u8; 6] = [0x02, 0x4e, 0, 0, 0, 1];
    const LO80: SocketAddr = SocketAddr::new(IpAddr::V4(core::net::Ipv4Addr::LOCALHOST), 80);

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn v4(ip: [u8; 4], prefix: u8) -> CellV4 {
        CellV4 {
            ip,
            prefix,
            ..CellV4::default()
        }
    }

    /// A stack on the loopback device, holding 127.0.0.1/8 as if DHCP had given it.
    fn stack(dev: &mut Loopback) -> Stack {
        let mut s = Stack::new(dev, Some(MAC), 7, 0);
        s.link_up();
        s.poll(0, dev); // the DHCP client's first event (Deconfigured) is out of the way
        s.configure(Some(v4([127, 0, 0, 1], 8)), None);
        s
    }

    #[test]
    fn tcp_round_trip_on_loopback() {
        let mut dev = Loopback::new(Medium::Ethernet);
        let mut s = stack(&mut dev);
        let mut server = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0; 1024]),
            tcp::SocketBuffer::new(vec![0; 1024]),
        );
        server.listen(80).unwrap();
        let server = s.sockets.add(server);

        let id = s.connect(LO80).unwrap();
        assert_eq!(s.connected(id), None);
        let (mut now, mut sent, mut got, mut request) = (0u64, false, Vec::new(), Vec::new());
        let mut eof = false;
        while now < 5000 && !eof {
            s.poll(now, &mut dev);
            if s.connected(id) == Some(Ok(())) && !sent {
                assert_eq!(s.send(id, b"GET /").unwrap(), 5);
                sent = true;
            }
            let srv = s.sockets.get_mut::<tcp::Socket>(server);
            if srv.can_recv() {
                srv.recv(|b| {
                    request.extend_from_slice(b);
                    (b.len(), ())
                })
                .unwrap();
                srv.send_slice(b"HTTP/1.1 204").unwrap();
                srv.close();
            }
            let mut buf = [0u8; 64];
            match s.recv(id, &mut buf) {
                Some(Ok(0)) => eof = true,
                Some(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Some(Err(e)) => panic!("recv {e}"),
                None => {}
            }
            now += 10;
        }
        assert_eq!(request, b"GET /");
        assert_eq!(got, b"HTTP/1.1 204");
        assert!(eof);

        s.close(id, now);
        assert_eq!(s.send(id, b"x"), Err(err::ARGUMENT)); // closed ids are gone at once
        for _ in 0..100 {
            s.poll(now, &mut dev);
            now += 100;
        }
        assert!(s.socks[id].is_none(), "the closed socket is freed");
    }

    #[test]
    fn connect_needs_an_address() {
        let mut dev = Loopback::new(Medium::Ethernet);
        let mut s = Stack::new(&mut dev, Some(MAC), 7, 0);
        assert_eq!(s.connect(sa("10.0.0.1:80")), Err(err::NOT_READY));
        s.link_up();
        assert_eq!(s.status().state, State::Configuring);
        assert_eq!(s.connect(sa("10.0.0.1:80")), Err(err::NOT_READY));
        assert_eq!(
            s.resolve("example.com", family::ANY).err(),
            Some(err::NOT_READY)
        );
        s.set_static([127, 0, 0, 1], 8);
        assert_eq!(s.connect(sa("[2001:db8::1]:80")), Err(err::NOT_READY));
    }

    #[test]
    fn socket_limit_and_reuse() {
        let mut dev = Loopback::new(Medium::Ethernet);
        let mut s = stack(&mut dev);
        let ids: Vec<usize> = (0..MAX_SOCKETS)
            .map(|_| s.connect(sa("127.0.0.1:9")).unwrap())
            .collect();
        assert_eq!(s.connect(sa("127.0.0.1:9")), Err(err::OVERFLOW));
        s.close(ids[3], 0);
        s.poll(0, &mut dev); // a socket closed before it connected is freed at once
        assert_eq!(s.connect(sa("127.0.0.1:9")), Ok(ids[3]));
    }

    #[test]
    fn link_down_drops_the_lease_and_connections() {
        let mut dev = Loopback::new(Medium::Ethernet);
        let mut s = stack(&mut dev);
        assert_eq!(s.status().ip, [127, 0, 0, 1]);
        assert_eq!(s.status().prefix, 8);
        let id = s.connect(sa("127.0.0.1:9")).unwrap();
        s.link_down();
        assert_eq!(s.status(), Status::default());
        assert_eq!(s.connected(id), Some(Err(err::COULD_NOT_CONNECT)));
        s.link_up();
        assert_eq!(s.status().state, State::Configuring);
    }

    #[test]
    fn udp_round_trip_on_loopback() {
        let mut dev = Loopback::new(Medium::Ethernet);
        let mut s = stack(&mut dev);
        let a = s.udp_open(5353).unwrap();
        let b = s.udp_open(0).unwrap();
        assert_eq!(s.udp_open(5353), Err(err::IN_USE));
        assert_eq!(s.send_to(b, sa("127.0.0.1:5353"), b"ping"), Ok(4));
        let mut buf = [0u8; 16];
        assert!(
            s.recv_from(a, &mut buf).is_none(),
            "nothing until the stack runs"
        );
        let mut now = 0;
        let mut got = None;
        while now < 3000 && got.is_none() {
            s.poll(now, &mut dev); // out (once ARP answered), and in again
            got = s.recv_from(a, &mut buf);
            now += 10;
        }
        let (n, from) = got.unwrap().unwrap();
        let port = from.port();
        assert_eq!(
            (&buf[..n], from.ip()),
            (&b"ping"[..], sa("127.0.0.1:0").ip())
        );
        assert!(port >= 49152, "from b's ephemeral port");
        assert_eq!(
            s.send_to(a, SocketAddr::new(from.ip(), port), b"pong!"),
            Ok(5)
        );
        let mut small = [0u8; 2];
        let mut got = None;
        while now < 6000 && got.is_none() {
            s.poll(now, &mut dev);
            got = s.recv_from(b, &mut small);
            now += 10;
        }
        assert_eq!(got, Some(Err(err::OVERFLOW)));
        assert_eq!(s.send(a, b"x"), Err(err::ARGUMENT), "not a TCP socket");
        s.close(a, 10);
        assert_eq!(
            s.udp_open(5353),
            Ok(a),
            "closed at once: the id and the port are free"
        );
    }

    #[test]
    fn listen_and_accept_on_loopback() {
        let mut dev = Loopback::new(Medium::Ethernet);
        let mut s = stack(&mut dev);
        let l = s.listen(8080).unwrap();
        assert_eq!(s.listen(8080), Err(err::IN_USE));
        assert_eq!(s.listen(0), Err(err::ARGUMENT));
        assert!(s.accept(l).is_none());
        let c = s.connect(sa("127.0.0.1:8080")).unwrap();
        let mut now = 0;
        let mut conn = None;
        while now < 2000 && conn.is_none() {
            s.poll(now, &mut dev);
            conn = s.accept(l);
            now += 10;
        }
        let (a, peer) = conn.unwrap().unwrap();
        assert_eq!(peer.ip(), sa("127.0.0.1:0").ip());
        assert!(peer.port() >= 49152);
        assert_ne!(a, l);
        assert_eq!(s.connected(c), Some(Ok(())));
        assert_eq!(s.send(a, b"hi").unwrap(), 2);
        let mut buf = [0u8; 8];
        let mut got = None;
        while now < 4000 && got.is_none() {
            s.poll(now, &mut dev);
            got = s.recv(c, &mut buf);
            now += 10;
        }
        assert_eq!(got, Some(Ok(2)));
        assert_eq!(&buf[..2], b"hi");
        assert!(s.accept(l).is_none(), "listening again");
        s.close(l, now);
        assert_eq!(s.listen(8080), Ok(l), "a listener goes at once");
    }

    #[test]
    fn a_static_address_has_no_dhcp() {
        let mut dev = Loopback::new(Medium::Ethernet);
        let mut s = Stack::new(&mut dev, Some(MAC), 7, 0);
        s.link_up();
        s.set_static([127, 0, 0, 1], 8);
        assert_eq!(s.status().state, State::Up);
        for t in 0..10 {
            s.poll(t * 100, &mut dev); // no DHCP to undo it
        }
        assert_eq!(s.status().ip, [127, 0, 0, 1]);
        assert!(matches!(
            s.resolve("localhost", family::ANY),
            Ok(Lookup::Ip(IpAddr::V4(a))) if a.octets() == [127, 0, 0, 1]
        ));
    }

    #[test]
    fn resolve_takes_dotted_addresses() {
        let mut dev = Loopback::new(Medium::Ethernet);
        let mut s = Stack::new(&mut dev, Some(MAC), 7, 0);
        assert!(matches!(
            s.resolve("192.168.3.20", family::ANY),
            Ok(Lookup::Ip(IpAddr::V4(a))) if a.octets() == [192, 168, 3, 20]
        ));
    }

    const CELL4: [u8; 4] = [10, 64, 0, 2];
    const CELL6: [u8; 16] = [0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];

    /// A cellular stack on a bare-IP loopback device with an IPv4 and an IPv6 address and no gateways, as MODEMD
    /// might give them; its DNS server is itself (`dns`: the tests answer on port 53).
    fn cell(dev: &mut Loopback, v6_only: bool) -> Stack {
        let mut s = Stack::new(dev, None, 9, 0);
        let v4 = CellV4 {
            ip: CELL4,
            prefix: 30,
            gateway: [0; 4],
            dns: [CELL4, [0; 4]],
        };
        let v6 = CellV6 {
            ip: CELL6,
            prefix: 64,
            gateway: [0; 16],
            dns: [CELL6, [0; 16]],
        };
        s.set_link(dev, 0, (!v6_only).then_some(v4), Some(v6));
        s
    }

    fn ip(a: impl Into<IpAddr>) -> IpAddr {
        a.into()
    }

    /// Poll until `f` gives something (5 s of stack time at most).
    fn until<T>(
        s: &mut Stack,
        dev: &mut Loopback,
        now: &mut u64,
        mut f: impl FnMut(&mut Stack) -> Option<T>,
    ) -> T {
        while *now < 5000 {
            s.poll(*now, dev);
            if let Some(v) = f(s) {
                return v;
            }
            *now += 10;
        }
        panic!("timed out");
    }

    #[test]
    fn cellular_tcp_and_udp_over_both_families() {
        let mut dev = Loopback::new(Medium::Ip);
        let mut s = cell(&mut dev, false);
        assert_eq!(s.status().ip, CELL4);
        assert_eq!((s.status6().up, s.status6().ip), (true, CELL6));
        assert!(s.has(family::V4) && s.has(family::V6));
        let mut now = 0;
        for to in [ip(CELL4), ip(CELL6)] {
            let l = s.listen(443).unwrap();
            let c = s.connect(SocketAddr::new(to, 443)).unwrap();
            let (a, peer) = until(&mut s, &mut dev, &mut now, |s| s.accept(l)).unwrap();
            assert_eq!(peer.ip(), to, "from our own address of that family");
            assert_eq!(s.connected(c), Some(Ok(())));
            assert_eq!(s.send(a, b"hello"), Ok(5));
            let mut buf = [0u8; 8];
            let n = until(&mut s, &mut dev, &mut now, |s| s.recv(c, &mut buf)).unwrap();
            assert_eq!(&buf[..n], b"hello");
            for id in [l, a, c] {
                s.close(id, now);
            }
            let (u, v) = (s.udp_open(5000).unwrap(), s.udp_open(0).unwrap());
            assert_eq!(s.send_to(v, SocketAddr::new(to, 5000), b"dgram"), Ok(5));
            let (n, from) =
                until(&mut s, &mut dev, &mut now, |s| s.recv_from(u, &mut buf)).unwrap();
            assert_eq!((&buf[..n], from.ip()), (&b"dgram"[..], to));
            s.close(u, now);
            s.close(v, now);
        }
        s.link_down();
        assert!(!s.has(family::ANY));
        assert_eq!(s.status6(), Status6::default());
    }

    #[test]
    fn routing_and_handover() {
        let (mut wdev, mut cdev) = (Loopback::new(Medium::Ethernet), Loopback::new(Medium::Ip));
        let mut w = Stack::new(&mut wdev, Some(MAC), 7, 0);
        w.link_up(); // Wi-Fi linked, no lease yet
        assert_eq!(route(None, None, family::ANY), None);
        assert_eq!(
            route(Some(&w), None, family::ANY),
            Some(Iface::WiFi),
            "it answers NotReady"
        );
        let mut c = cell(&mut cdev, false);
        assert_eq!(route(Some(&w), Some(&c), family::ANY), Some(Iface::Cell));
        // a connection made over cellular
        let mut now = 0;
        let l = c.listen(80).unwrap();
        let id = c.connect(SocketAddr::new(ip(CELL4), 80)).unwrap();
        until(&mut c, &mut cdev, &mut now, |c| c.connected(id)).unwrap();
        // Wi-Fi gets its lease: new sockets go there, IPv6 still over cellular (no IPv6 on Wi-Fi)
        w.configure(Some(v4([127, 0, 0, 1], 8)), None);
        assert_eq!(route(Some(&w), Some(&c), family::ANY), Some(Iface::WiFi));
        assert_eq!(route(Some(&w), Some(&c), family::V4), Some(Iface::WiFi));
        assert_eq!(route(Some(&w), Some(&c), family::V6), Some(Iface::Cell));
        // the old connection stays on cellular until the cellular link goes
        assert_eq!(c.send(id, b"x"), Ok(1));
        c.link_down();
        assert_eq!(c.connected(id), Some(Err(err::COULD_NOT_CONNECT)));
        assert_eq!(
            route(Some(&w), Some(&c), family::V6),
            Some(Iface::WiFi),
            "and NotReady there"
        );
        c.close(l, now);
        // ids carry their interface
        for (iface, local) in [
            (Iface::WiFi, 0),
            (Iface::WiFi, 23),
            (Iface::Cell, 0),
            (Iface::Cell, 23),
        ] {
            assert_eq!(split_id(socket_id(iface, local)), Some((iface, local)));
        }
        assert_eq!(split_id(2 * MAX_SOCKETS), None);
    }

    /// Loopback with another MTU (the cellular link's, from CELL_LINK).
    struct Mtu(Loopback, usize);

    impl Device for Mtu {
        type RxToken<'a> = <Loopback as Device>::RxToken<'a>;
        type TxToken<'a> = <Loopback as Device>::TxToken<'a>;
        fn receive(&mut self, t: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
            self.0.receive(t)
        }
        fn transmit(&mut self, t: Instant) -> Option<Self::TxToken<'_>> {
            self.0.transmit(t)
        }
        fn capabilities(&self) -> smoltcp::phy::DeviceCapabilities {
            let mut c = self.0.capabilities();
            c.max_transmission_unit = self.1;
            c
        }
    }

    #[test]
    fn a_new_mtu_keeps_the_sockets() {
        let mut dev = Mtu(Loopback::new(Medium::Ip), 1500);
        let mut s = Stack::new(&mut dev, None, 9, 0);
        let link =
            |s: &mut Stack, dev: &mut Mtu, now| s.set_link(dev, now, Some(v4(CELL4, 30)), None);
        link(&mut s, &mut dev, 0);
        let mut now = 0;
        let poll = |s: &mut Stack, dev: &mut Mtu, now: &mut u64| {
            s.poll(*now, dev);
            *now += 10;
        };
        let l = s.listen(80).unwrap();
        let c = s.connect(SocketAddr::new(ip(CELL4), 80)).unwrap();
        let mut a = None;
        while a.is_none() && now < 5000 {
            poll(&mut s, &mut dev, &mut now);
            a = s.accept(l);
        }
        let (a, _) = a.unwrap().unwrap();
        dev.1 = 1280;
        link(&mut s, &mut dev, now);
        assert_eq!(s.mtu, 1280);
        assert_eq!(s.send(a, b"after"), Ok(5), "the connection is still there");
        let mut buf = [0u8; 8];
        let mut got = None;
        while got.is_none() && now < 10_000 {
            poll(&mut s, &mut dev, &mut now);
            got = s.recv(c, &mut buf);
        }
        assert_eq!(got, Some(Ok(5)));
        assert_eq!(&buf[..5], b"after");
    }

    /// Answer the DNS query waiting on `srv` (a UDP socket on port 53): `None` gives NXDOMAIN, 4 bytes an A record,
    /// 16 an AAAA one; returns its type.
    fn answer_dns(s: &mut Stack, srv: usize, answer: Option<&[u8]>) -> Option<u16> {
        answer_dns_from(s, srv, answer).map(|(t, _)| t)
    }

    /// [`answer_dns`], and the address the query came from: our own address of the server's family.
    fn answer_dns_from(s: &mut Stack, srv: usize, answer: Option<&[u8]>) -> Option<(u16, IpAddr)> {
        let mut q = [0u8; 512];
        let (n, from) = s.recv_from(srv, &mut q)?.unwrap();
        let qtype = u16::from_be_bytes([q[n - 4], q[n - 3]]);
        let mut r = q[..n].to_vec();
        r[2] |= 0x80; // a response
        match answer {
            None => r[3] = (r[3] & 0xf0) | 3, // NXDOMAIN
            Some(a) => {
                r[7] = 1; // one answer: the name by pointer, A or AAAA, IN, TTL 60
                let t = if a.len() == 4 { 1 } else { 28 };
                r.extend_from_slice(&[0xc0, 12, 0, t, 0, 1, 0, 0, 0, 60, 0, a.len() as u8]);
                r.extend_from_slice(a);
            }
        }
        assert_eq!(s.send_to(srv, from, &r), Ok(r.len()));
        Some((qtype, from.ip()))
    }

    #[test]
    fn resolve_prefers_ipv4_then_asks_aaaa() {
        let mut dev = Loopback::new(Medium::Ip);
        let mut s = cell(&mut dev, false);
        let srv = s.udp_open(53).unwrap();
        let Ok(Lookup::Query(mut q)) = s.resolve("v6only.example", family::ANY) else {
            panic!("a query")
        };
        let mut now = 0;
        let first = until(&mut s, &mut dev, &mut now, |s| answer_dns(s, srv, None));
        assert_eq!(first, 1, "A first");
        let retry = until(&mut s, &mut dev, &mut now, |s| {
            assert!(s.resolve_result(&mut q).is_none(), "asks again");
            answer_dns(s, srv, None)
        });
        assert_eq!(retry, 1, "A again, of the next server");
        let second = until(&mut s, &mut dev, &mut now, |s| {
            assert!(s.resolve_result(&mut q).is_none(), "goes on as AAAA");
            answer_dns(s, srv, Some(&CELL6))
        });
        assert_eq!(second, 28);
        let got = until(&mut s, &mut dev, &mut now, |s| s.resolve_result(&mut q));
        assert_eq!(got, Ok(ip(CELL6)));
        // IPv4 only: one A query (and its retry), its failure is the answer
        let Ok(Lookup::Query(mut q)) = s.resolve("v6only.example", family::V4) else {
            panic!("a query")
        };
        until(&mut s, &mut dev, &mut now, |s| answer_dns(s, srv, None));
        until(&mut s, &mut dev, &mut now, |s| {
            assert!(s.resolve_result(&mut q).is_none());
            answer_dns(s, srv, None)
        });
        let got = until(&mut s, &mut dev, &mut now, |s| s.resolve_result(&mut q));
        assert_eq!(got, Err(err::NOT_FOUND));
        // a v6-only link asks AAAA at once; literals need no query
        let mut dev = Loopback::new(Medium::Ip);
        let mut s = cell(&mut dev, true);
        let srv = s.udp_open(53).unwrap();
        let Ok(Lookup::Query(_)) = s.resolve("example.com", family::ANY) else {
            panic!("a query")
        };
        assert_eq!(
            until(&mut s, &mut dev, &mut now, |s| answer_dns(s, srv, None)),
            28
        );
        assert!(matches!(
            s.resolve("2001:db8::7", family::ANY),
            Ok(Lookup::Ip(IpAddr::V6(_)))
        ));
    }

    #[test]
    fn dns_asks_the_next_server_and_remembers() {
        let mut dev = Loopback::new(Medium::Ip);
        let mut s = cell(&mut dev, false); // servers: CELL4's, then CELL6's
        let srv = s.udp_open(53).unwrap();
        let mut now = 0;
        let Ok(Lookup::Query(mut q)) = s.resolve("a.example", family::V4) else {
            panic!("a query")
        };
        let (_, from) = until(&mut s, &mut dev, &mut now, |s| {
            answer_dns_from(s, srv, None)
        });
        assert_eq!(from, ip(CELL4), "the first server");
        let (t, from) = until(&mut s, &mut dev, &mut now, |s| {
            assert!(s.resolve_result(&mut q).is_none());
            answer_dns_from(s, srv, Some(&[192, 0, 2, 7]))
        });
        assert_eq!(
            (t, from),
            (1, ip(CELL6)),
            "the retry goes to the second server"
        );
        let got = until(&mut s, &mut dev, &mut now, |s| s.resolve_result(&mut q));
        assert_eq!(got, Ok(ip([192, 0, 2, 7])));
        // remembered (names are case-blind), per family asked
        assert!(
            matches!(s.resolve("A.Example", family::V4), Ok(Lookup::Ip(a)) if a == ip([192, 0, 2, 7]))
        );
        let Ok(Lookup::Query(q6)) = s.resolve("a.example", family::V6) else {
            panic!("another family, another query")
        };
        s.resolve_cancel(q6);
        // a name that isn't there, twice: remembered for 30 s
        let Ok(Lookup::Query(mut q)) = s.resolve("gone.example", family::V4) else {
            panic!("a query")
        };
        until(&mut s, &mut dev, &mut now, |s| answer_dns(s, srv, None));
        until(&mut s, &mut dev, &mut now, |s| {
            assert!(s.resolve_result(&mut q).is_none());
            answer_dns(s, srv, None)
        });
        let got = until(&mut s, &mut dev, &mut now, |s| s.resolve_result(&mut q));
        assert_eq!(got, Err(err::NOT_FOUND));
        assert!(matches!(
            s.resolve("gone.example", family::V4),
            Err(err::NOT_FOUND)
        ));
        s.poll(now + DNS_FAIL_MS, &mut dev);
        assert!(matches!(
            s.resolve("gone.example", family::V4),
            Ok(Lookup::Query(_))
        ));
        assert!(
            matches!(s.resolve("a.example", family::V4), Ok(Lookup::Ip(_))),
            "60 s"
        );
        s.poll(now + DNS_OK_MS, &mut dev);
        assert!(matches!(
            s.resolve("a.example", family::V4),
            Ok(Lookup::Query(_))
        ));
    }

    #[test]
    fn a_dns_timeout_is_not_remembered() {
        let mut dev = Loopback::new(Medium::Ip);
        let mut s = cell(&mut dev, false);
        let _srv = s.udp_open(53).unwrap(); // takes the queries, never answers
        let Ok(Lookup::Query(mut q)) = s.resolve("slow.example", family::V4) else {
            panic!("a query")
        };
        let mut now = 0;
        let got = loop {
            s.poll(now, &mut dev);
            if let Some(r) = s.resolve_result(&mut q) {
                break r;
            }
            now += 100;
            assert!(now < 60_000, "smoltcp gives up after 10 s a server");
        };
        assert_eq!(got, Err(err::NOT_FOUND));
        assert!(
            (20_000..25_000).contains(&now),
            "both servers, no retry: {now}"
        );
        assert!(matches!(
            s.resolve("slow.example", family::V4),
            Ok(Lookup::Query(_))
        ));
    }
}
