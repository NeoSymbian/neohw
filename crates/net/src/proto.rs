// SPDX-License-Identifier: Apache-2.0
//! The NeoNet IPC API (server NEONET.EXE, docs hardware/wifi.md W5): names, function numbers, errors and the status record,
//! shared by the server and [`crate::client`].
//!
//! | Function | Arguments | Completes with |
//! |---|---|---|
//! | `STATUS` | 0: out des (>= [`STATUS_SIZE`]) | 0, the [`Status`] written |
//! | `RESOLVE` | 0: the name (des8), 1: out des (4 bytes; 1.2: >= [`ADDR_SIZE`]), (1.2) 2: the [`family`] wanted | 0 and the address, or an error (later) |
//! | `CONNECT` | 0: IPv4 address (big-endian u32), 1: port (1.2: [`port_arg`]), (1.2, IPv6) 2: the address (des8, 16 bytes) | the socket id once established, or an error (later) |
//! | `SEND` | 0: socket id, 1: data (des8, <= [`MAX_IO`]) | bytes taken (> 0), waiting while the send buffer is full |
//! | `RECV` | 0: socket id, 1: out des | bytes read (0 = the peer closed), waiting until data arrives |
//! | `CLOSE` | 0: socket id | 0 |
//! | `UDP_OPEN` | 0: local port (0: any) | the socket id |
//! | `SEND_TO` | 0: socket id, 1: data (des8, <= [`MAX_IO`]), 2: the address (des8, an endpoint) | bytes sent, waiting while the send buffer is full |
//! | `RECV_FROM` | 0: socket id, 1: out des, 2: out des for the sender (an endpoint) | bytes read, waiting for a datagram (`KErrOverflow`: it didn't fit and is gone) |
//! | `LISTEN` | 0: local port | the listening socket id |
//! | `ACCEPT` | 0: listening socket id, 1: out des for the peer (an endpoint) | the connection's socket id, waiting for one |
//! | `CELL_LINK` (1.2) | 0: a [`CellLink`] (des8, [`CELL_LINK_SIZE`]); only from MODEMD ([`MODEMD_SID`]) | 0 (`KErrPermissionDenied` from anyone else, `KErrArgument` for a bad record) |
//! | `USAGE` (1.2) | 0: out des (>= [`USAGE_SIZE`]) | 0, [`encode_usage`]'s record written |
//! | `STATUS6` (1.2) | 0: out des (>= [`STATUS6_SIZE`]) | 0, the [`Status6`] written |
//!
//! A socket belongs to the session that opened it and closes with it. An endpoint on the wire is [`encode_endpoint`]'s 6
//! bytes (IPv4, API 1.0/1.1) or (1.2) [`encode_endpoint6`]'s [`ENDPOINT6_SIZE`] bytes with an address-family byte; the
//! server reads either by its length, and writes a peer (RECV_FROM, ACCEPT) as [`endpoint_for`] the client's buffer: 6
//! bytes into a 1.1 client's 6-byte buffer, which can't take an IPv6 peer (`KErrNotSupported`). LISTEN and UDP_OPEN
//! take both families. Ops 7-11 came with API 1.1 (W7), ops 12-14 with 1.2 (C10); an older server answers them
//! `KErrNotSupported`.

use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// The server's name.
pub const NAME: &str = "NeoNet";
/// The major version a client sends; the server refuses others.
pub const VERSION_MAJOR: u8 = 1;
/// (1.2) The minor version the client sends; the server needs none (1.2 requests carry their own form).
pub const VERSION_MINOR: u8 = 2;
/// MODEMD.EXE's secure ID: the only sender [`op::CELL_LINK`] takes.
pub const MODEMD_SID: u32 = 0xE000_3001;
/// Bytes of an encoded IPv4 address and port.
pub const ENDPOINT_SIZE: usize = 6;

/// `{IPv4 address, port (big-endian)}`, as SEND_TO, RECV_FROM and ACCEPT carry it.
pub fn encode_endpoint(ip: [u8; 4], port: u16) -> [u8; ENDPOINT_SIZE] {
    let p = port.to_be_bytes();
    [ip[0], ip[1], ip[2], ip[3], p[0], p[1]]
}

pub fn decode_endpoint(b: &[u8]) -> Option<([u8; 4], u16)> {
    let b: &[u8; ENDPOINT_SIZE] = b.try_into().ok()?;
    Some(([b[0], b[1], b[2], b[3]], u16::from_be_bytes([b[4], b[5]])))
}

/// (1.2) The address families: an endpoint's and an address's first byte, RESOLVE's arg 2, CONNECT's [`port_arg`].
pub mod family {
    /// RESOLVE: either, IPv4 when the name has both
    pub const ANY: u8 = 0;
    pub const V4: u8 = 4;
    pub const V6: u8 = 6;
}

/// (1.2) Bytes of an encoded address with its family.
pub const ADDR_SIZE: usize = 17;
/// (1.2) Bytes of an encoded endpoint with its family.
pub const ENDPOINT6_SIZE: usize = 19;

/// (1.2) `{family, address[16]}` (an IPv4 address in the first 4 bytes, the rest 0), as RESOLVE answers a 1.2 client.
pub fn encode_addr(ip: IpAddr) -> [u8; ADDR_SIZE] {
    let mut b = [0u8; ADDR_SIZE];
    match ip {
        IpAddr::V4(a) => {
            b[0] = family::V4;
            b[1..5].copy_from_slice(&a.octets());
        }
        IpAddr::V6(a) => {
            b[0] = family::V6;
            b[1..].copy_from_slice(&a.octets());
        }
    }
    b
}

pub fn decode_addr(b: &[u8]) -> Option<IpAddr> {
    let b: &[u8; ADDR_SIZE] = b.try_into().ok()?;
    match b[0] {
        family::V4 if b[5..].iter().all(|&x| x == 0) => {
            Some(Ipv4Addr::new(b[1], b[2], b[3], b[4]).into())
        }
        family::V6 => Some(Ipv6Addr::from(<[u8; 16]>::try_from(&b[1..]).ok()?).into()),
        _ => None,
    }
}

/// (1.2) `{family, port (big-endian), address[16]}` (an IPv4 address in the first 4 bytes); IPv6's flow info and scope
/// are not carried.
pub fn encode_endpoint6(to: SocketAddr) -> [u8; ENDPOINT6_SIZE] {
    let a = encode_addr(to.ip());
    let p = to.port().to_be_bytes();
    let mut b = [0u8; ENDPOINT6_SIZE];
    b[0] = a[0];
    b[1..3].copy_from_slice(&p);
    b[3..].copy_from_slice(&a[1..]);
    b
}

/// An endpoint of either form, by its length: 6 bytes (1.1, IPv4) or [`ENDPOINT6_SIZE`] (1.2).
pub fn decode_any_endpoint(b: &[u8]) -> Option<SocketAddr> {
    if let Some((ip, port)) = decode_endpoint(b) {
        return Some(SocketAddr::new(ip.into(), port));
    }
    let b: &[u8; ENDPOINT6_SIZE] = b.try_into().ok()?;
    let mut a = [0u8; ADDR_SIZE];
    a[0] = b[0];
    a[1..].copy_from_slice(&b[3..]);
    Some(SocketAddr::new(
        decode_addr(&a)?,
        u16::from_be_bytes([b[1], b[2]]),
    ))
}

/// The endpoint the server writes into a client's buffer of `room` bytes: the 1.2 form when it fits, else the 1.1
/// form for IPv4; `None` (`KErrNotSupported`) for an IPv6 peer and a 1.1 buffer.
pub fn endpoint_for(peer: SocketAddr, room: usize) -> Option<([u8; ENDPOINT6_SIZE], usize)> {
    if room >= ENDPOINT6_SIZE {
        return Some((encode_endpoint6(peer), ENDPOINT6_SIZE));
    }
    let SocketAddr::V4(v4) = peer else {
        return None;
    };
    let mut b = [0u8; ENDPOINT6_SIZE];
    b[..ENDPOINT_SIZE].copy_from_slice(&encode_endpoint(v4.ip().octets(), v4.port()));
    Some((b, ENDPOINT_SIZE))
}

/// (1.2) CONNECT's arg 1: the port, with the address's family in bits 16-23 (0 or [`family::V4`]: arg 0 holds the
/// IPv4 address, as 1.1 sends it; [`family::V6`]: arg 2 holds the 16-byte address).
pub fn port_arg(port: u16, family: u8) -> i32 {
    i32::from(port) | i32::from(family) << 16
}

/// CONNECT's arg 1 as (port, family); `None` for an unknown family or stray high bits.
pub fn split_port_arg(arg: i32) -> Option<(u16, u8)> {
    let family = (arg >> 16) as u8;
    (arg >> 24 == 0 && matches!(family, 0 | family::V4 | family::V6))
        .then_some((arg as u16, if family == 0 { family::V4 } else { family }))
}

/// Bytes one SEND or RECV moves at most.
pub const MAX_IO: usize = 8 * 1024;

pub mod op {
    pub const STATUS: i32 = 1;
    pub const RESOLVE: i32 = 2;
    pub const CONNECT: i32 = 3;
    pub const SEND: i32 = 4;
    pub const RECV: i32 = 5;
    pub const CLOSE: i32 = 6;
    pub const UDP_OPEN: i32 = 7;
    pub const SEND_TO: i32 = 8;
    pub const RECV_FROM: i32 = 9;
    pub const LISTEN: i32 = 10;
    pub const ACCEPT: i32 = 11;
    /// (1.2, MODEMD only) the cellular link and its addresses
    pub const CELL_LINK: i32 = 12;
    /// (1.2) the cellular data used per month
    pub const USAGE: i32 = 13;
    /// (1.2) the cellular IPv6 address
    pub const STATUS6: i32 = 14;
}

/// The Symbian error codes the API answers with (`e32err.h`).
pub mod err {
    pub const NOT_FOUND: i32 = -1;
    pub const GENERAL: i32 = -2;
    pub const CANCEL: i32 = -3;
    pub const NOT_SUPPORTED: i32 = -5;
    pub const ARGUMENT: i32 = -6;
    pub const OVERFLOW: i32 = -9;
    pub const IN_USE: i32 = -14;
    pub const NOT_READY: i32 = -18;
    pub const TIMED_OUT: i32 = -33;
    pub const COULD_NOT_CONNECT: i32 = -34;
    pub const DISCONNECTED: i32 = -36;
    pub const PERMISSION_DENIED: i32 = -46;
}

/// Where the network is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    /// No Wi-Fi link.
    #[default]
    Down = 0,
    /// Linked, asking DHCP for an address.
    Configuring = 1,
    /// An address is held.
    Up = 2,
}

/// (1.2) Which link new sockets use: [`Status`]'s byte 3 (0 from a 1.1 server).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Bearer {
    #[default]
    None = 0,
    WiFi = 1,
    Cellular = 2,
}

/// The network's state and its IPv4 lease, of the [`Bearer`] (1.2; Wi-Fi's DHCP lease or the cellular link's address).
/// Addresses are IPv4 octets; `0.0.0.0` means none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    pub bearer: Bearer,
    pub ip: [u8; 4],
    pub prefix: u8,
    pub gateway: [u8; 4],
    pub dns: [[u8; 4]; 2],
}

/// Bytes of an encoded [`Status`].
pub const STATUS_SIZE: usize = 20;

impl Status {
    /// `{version 1, state, prefix, bearer (1.2; 0 before), ip, gateway, dns 1, dns 2}`.
    pub fn encode(&self) -> [u8; STATUS_SIZE] {
        let mut b = [0u8; STATUS_SIZE];
        b[0] = 1;
        b[1] = self.state as u8;
        b[2] = self.prefix;
        b[3] = self.bearer as u8;
        b[4..8].copy_from_slice(&self.ip);
        b[8..12].copy_from_slice(&self.gateway);
        b[12..16].copy_from_slice(&self.dns[0]);
        b[16..20].copy_from_slice(&self.dns[1]);
        b
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < STATUS_SIZE || b[0] != 1 {
            return None;
        }
        let state = match b[1] {
            0 => State::Down,
            1 => State::Configuring,
            2 => State::Up,
            _ => return None,
        };
        let bearer = match b[3] {
            0 => Bearer::None,
            1 => Bearer::WiFi,
            2 => Bearer::Cellular,
            _ => return None,
        };
        let ip4 = |at: usize| -> [u8; 4] { b[at..at + 4].try_into().unwrap() };
        Some(Self {
            state,
            bearer,
            ip: ip4(4),
            prefix: b[2],
            gateway: ip4(8),
            dns: [ip4(12), ip4(16)],
        })
    }
}

/// (1.2) The cellular link's IPv6 address ([`op::STATUS6`]); all-zero addresses mean none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status6 {
    /// an IPv6 address is held
    pub up: bool,
    pub ip: [u8; 16],
    pub prefix: u8,
    pub gateway: [u8; 16],
    pub dns: [[u8; 16]; 2],
}

/// Bytes of an encoded [`Status6`].
pub const STATUS6_SIZE: usize = 68;

impl Status6 {
    /// `{version 1, up, prefix, 0, ip[16], gateway[16], dns 1[16], dns 2[16]}`.
    pub fn encode(&self) -> [u8; STATUS6_SIZE] {
        let mut b = [0u8; STATUS6_SIZE];
        b[..3].copy_from_slice(&[1, self.up as u8, self.prefix]);
        for (i, a) in [self.ip, self.gateway, self.dns[0], self.dns[1]]
            .iter()
            .enumerate()
        {
            b[4 + 16 * i..20 + 16 * i].copy_from_slice(a);
        }
        b
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        if b.len() < STATUS6_SIZE || b[0] != 1 || b[1] > 1 || b[2] > 128 {
            return None;
        }
        let a = |i: usize| -> [u8; 16] { b[4 + 16 * i..20 + 16 * i].try_into().unwrap() };
        Some(Self {
            up: b[1] == 1,
            ip: a(0),
            prefix: b[2],
            gateway: a(1),
            dns: [a(2), a(3)],
        })
    }
}

/// (1.2) The cellular link's IPv4 settings (WDS runtime settings).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellV4 {
    pub ip: [u8; 4],
    pub prefix: u8,
    pub gateway: [u8; 4],
    pub dns: [[u8; 4]; 2],
}

/// (1.2) The cellular link's IPv6 settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellV6 {
    pub ip: [u8; 16],
    pub prefix: u8,
    pub gateway: [u8; 16],
    pub dns: [[u8; 16]; 2],
}

/// (1.2) What MODEMD tells NEONET with [`op::CELL_LINK`]: the link is up (CellLink started) with these addresses, or
/// down (the rest ignored). Each family is there only when its bearer is up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CellLink {
    pub up: bool,
    pub mtu: u16,
    pub v4: Option<CellV4>,
    pub v6: Option<CellV6>,
}

/// Bytes of an encoded [`CellLink`].
pub const CELL_LINK_SIZE: usize = 88;

impl CellLink {
    /// `{version 1, up, flags (bit 0: v4, bit 1: v6), v4 prefix, mtu (u16 LE), v6 prefix, 0, v4 ip[4], gateway[4],
    /// dns 1[4], dns 2[4], v6 ip[16], gateway[16], dns 1[16], dns 2[16]}`; an absent family's bytes are 0.
    pub fn encode(&self) -> [u8; CELL_LINK_SIZE] {
        let mut b = [0u8; CELL_LINK_SIZE];
        let v4 = self.v4.unwrap_or_default();
        let v6 = self.v6.unwrap_or_default();
        let flags = self.v4.is_some() as u8 | (self.v6.is_some() as u8) << 1;
        let mtu = self.mtu.to_le_bytes();
        b[..8].copy_from_slice(&[
            1,
            self.up as u8,
            flags,
            v4.prefix,
            mtu[0],
            mtu[1],
            v6.prefix,
            0,
        ]);
        for (i, a) in [v4.ip, v4.gateway, v4.dns[0], v4.dns[1]].iter().enumerate() {
            b[8 + 4 * i..12 + 4 * i].copy_from_slice(a);
        }
        for (i, a) in [v6.ip, v6.gateway, v6.dns[0], v6.dns[1]].iter().enumerate() {
            b[24 + 16 * i..40 + 16 * i].copy_from_slice(a);
        }
        b
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        let b: &[u8; CELL_LINK_SIZE] = b.try_into().ok()?;
        if b[0] != 1 || b[1] > 1 || b[2] > 3 || b[3] > 32 || b[6] > 128 {
            return None;
        }
        let a4 = |i: usize| -> [u8; 4] { b[8 + 4 * i..12 + 4 * i].try_into().unwrap() };
        let a6 = |i: usize| -> [u8; 16] { b[24 + 16 * i..40 + 16 * i].try_into().unwrap() };
        Some(Self {
            up: b[1] == 1,
            mtu: u16::from_le_bytes([b[4], b[5]]),
            v4: (b[2] & 1 != 0).then(|| CellV4 {
                ip: a4(0),
                prefix: b[3],
                gateway: a4(1),
                dns: [a4(2), a4(3)],
            }),
            v6: (b[2] & 2 != 0).then(|| CellV6 {
                ip: a6(0),
                prefix: b[6],
                gateway: a6(1),
                dns: [a6(2), a6(3)],
            }),
        })
    }
}

/// (1.2) One month of cellular data ([`op::USAGE`]), counted at the device (IP packets, both families).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UsageMonth {
    /// when the period began: UTC, Unix seconds
    pub start_utc: i64,
    /// the local offset east of UTC (seconds) then, so the month shows in the time zone it was counted in
    pub offset: i32,
    /// not counted from its start (the first month, or the file was lost)
    pub partial: bool,
    pub rx: u64,
    pub tx: u64,
}

/// The months [`op::USAGE`] answers at most: the current one and the ones before it.
pub const USAGE_MONTHS: usize = 6;
const MONTH_SIZE: usize = 32;
/// Bytes of [`encode_usage`]'s record with [`USAGE_MONTHS`] months.
pub const USAGE_SIZE: usize = 4 + USAGE_MONTHS * MONTH_SIZE;

/// `{version 1, count, 0, 0}`, then per month, newest (the current one) first: `{start_utc (i64 LE), offset (i32 LE),
/// flags (bit 0: partial), 0, 0, 0, rx (u64 LE), tx (u64 LE)}`. Months past [`USAGE_MONTHS`] are left out. Returns
/// the bytes used.
pub fn encode_usage(months: &[UsageMonth], out: &mut [u8; USAGE_SIZE]) -> usize {
    let n = months.len().min(USAGE_MONTHS);
    out.fill(0);
    out[..2].copy_from_slice(&[1, n as u8]);
    for (i, m) in months[..n].iter().enumerate() {
        let b = &mut out[4 + i * MONTH_SIZE..4 + (i + 1) * MONTH_SIZE];
        b[..8].copy_from_slice(&m.start_utc.to_le_bytes());
        b[8..12].copy_from_slice(&m.offset.to_le_bytes());
        b[12] = m.partial as u8;
        b[16..24].copy_from_slice(&m.rx.to_le_bytes());
        b[24..32].copy_from_slice(&m.tx.to_le_bytes());
    }
    4 + n * MONTH_SIZE
}

/// The months in an [`encode_usage`] record (newest first) and how many there are.
pub fn decode_usage(b: &[u8]) -> Option<([UsageMonth; USAGE_MONTHS], usize)> {
    let n = usize::from(*b.get(1)?);
    if b[0] != 1 || n > USAGE_MONTHS || b.len() < 4 + n * MONTH_SIZE {
        return None;
    }
    let mut months = [UsageMonth::default(); USAGE_MONTHS];
    for (i, m) in months[..n].iter_mut().enumerate() {
        let b = &b[4 + i * MONTH_SIZE..4 + (i + 1) * MONTH_SIZE];
        *m = UsageMonth {
            start_utc: i64::from_le_bytes(b[..8].try_into().unwrap()),
            offset: i32::from_le_bytes(b[8..12].try_into().unwrap()),
            partial: b[12] & 1 != 0,
            rx: u64::from_le_bytes(b[16..24].try_into().unwrap()),
            tx: u64::from_le_bytes(b[24..32].try_into().unwrap()),
        };
    }
    Some((months, n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trip() {
        let s = Status {
            state: State::Up,
            bearer: Bearer::Cellular,
            ip: [192, 168, 3, 57],
            prefix: 24,
            gateway: [192, 168, 3, 1],
            dns: [[192, 168, 3, 1], [8, 8, 8, 8]],
        };
        assert_eq!(Status::decode(&s.encode()), Some(s));
        assert_eq!(
            Status::decode(&Status::default().encode()),
            Some(Status::default())
        );
    }

    #[test]
    fn endpoints_round_trip() {
        let b = encode_endpoint([192, 168, 3, 1], 53);
        assert_eq!(b, [192, 168, 3, 1, 0, 53]);
        assert_eq!(decode_endpoint(&b), Some(([192, 168, 3, 1], 53)));
        assert_eq!(decode_endpoint(&b[..5]), None);
    }

    #[test]
    fn status_rejects_bad_records() {
        let mut b = Status::default().encode();
        assert_eq!(Status::decode(&b[..STATUS_SIZE - 1]), None);
        b[1] = 3;
        assert_eq!(Status::decode(&b), None);
        b[1] = 0;
        b[3] = 3;
        assert_eq!(Status::decode(&b), None);
        b[3] = 0;
        b[0] = 2;
        assert_eq!(Status::decode(&b), None);
    }

    #[test]
    fn a_1_1_status_reads_as_no_bearer() {
        let mut b = Status::default().encode();
        b[1] = 2;
        assert_eq!(
            Status::decode(&b).map(|s| (s.state, s.bearer)),
            Some((State::Up, Bearer::None))
        );
    }

    #[test]
    fn endpoints_of_both_forms() {
        let v6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        let v4: SocketAddr = "10.0.0.2:53".parse().unwrap();
        let b = encode_endpoint6(v6);
        assert_eq!(&b[..3], &[family::V6, 1, 187]);
        assert_eq!(decode_any_endpoint(&b), Some(v6));
        let b4 = encode_endpoint6(v4);
        assert_eq!(b4[..7], [family::V4, 0, 53, 10, 0, 0, 2]);
        assert_eq!(decode_any_endpoint(&b4), Some(v4));
        // a 1.1 client's 6 bytes still decode
        assert_eq!(
            decode_any_endpoint(&encode_endpoint([10, 0, 0, 2], 53)),
            Some(v4)
        );
        // a bad family, stray bytes after an IPv4 address, other lengths
        let mut bad = b4;
        bad[0] = 5;
        assert_eq!(decode_any_endpoint(&bad), None);
        bad = b4;
        bad[18] = 1;
        assert_eq!(decode_any_endpoint(&bad), None);
        assert_eq!(decode_any_endpoint(&b[..18]), None);
        // what the server writes back into each client's buffer
        assert_eq!(
            endpoint_for(v6, ENDPOINT6_SIZE).map(|e| e.1),
            Some(ENDPOINT6_SIZE)
        );
        assert_eq!(endpoint_for(v6, ENDPOINT_SIZE), None);
        let (e, n) = endpoint_for(v4, ENDPOINT_SIZE).unwrap();
        assert_eq!(&e[..n], &[10, 0, 0, 2, 0, 53]);
    }

    #[test]
    fn addresses_and_connect_ports() {
        for ip in ["8.8.4.4", "2001:4860:4860::8844"] {
            let ip: IpAddr = ip.parse().unwrap();
            assert_eq!(decode_addr(&encode_addr(ip)), Some(ip));
        }
        assert_eq!(decode_addr(&[4; ADDR_SIZE]), None);
        assert_eq!(decode_addr(&[6; 16]), None);
        assert_eq!(
            split_port_arg(port_arg(443, family::V6)),
            Some((443, family::V6))
        );
        assert_eq!(
            split_port_arg(port_arg(80, family::V4)),
            Some((80, family::V4))
        );
        // a 1.1 client's bare port is IPv4
        assert_eq!(split_port_arg(80), Some((80, family::V4)));
        assert_eq!(split_port_arg(5 << 16 | 80), None);
        assert_eq!(split_port_arg(-1), None);
    }

    #[test]
    fn status6_round_trip() {
        let s = Status6 {
            up: true,
            ip: [0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7],
            prefix: 64,
            gateway: [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
            dns: [[0x20; 16], [0x26; 16]],
        };
        assert_eq!(Status6::decode(&s.encode()), Some(s));
        assert_eq!(
            Status6::decode(&Status6::default().encode()),
            Some(Status6::default())
        );
        assert_eq!(Status6::decode(&s.encode()[..STATUS6_SIZE - 1]), None);
        let mut b = s.encode();
        b[2] = 129;
        assert_eq!(Status6::decode(&b), None);
    }

    #[test]
    fn cell_link_round_trip() {
        let v4 = CellV4 {
            ip: [10, 64, 1, 2],
            prefix: 30,
            gateway: [10, 64, 1, 1],
            dns: [[8, 8, 8, 8], [1, 1, 1, 1]],
        };
        let v6 = CellV6 {
            ip: [0x2a; 16],
            prefix: 64,
            gateway: [0; 16],
            dns: [[0x20; 16], [0; 16]],
        };
        for link in [
            CellLink {
                up: true,
                mtu: 1500,
                v4: Some(v4),
                v6: Some(v6),
            },
            CellLink {
                up: true,
                mtu: 1430,
                v4: None,
                v6: Some(v6),
            },
            CellLink {
                up: true,
                mtu: 1500,
                v4: Some(v4),
                v6: None,
            },
            CellLink::default(),
        ] {
            assert_eq!(CellLink::decode(&link.encode()), Some(link));
        }
        let b = CellLink {
            up: true,
            mtu: 1500,
            v4: Some(v4),
            v6: None,
        }
        .encode();
        assert_eq!(&b[..12], &[1, 1, 1, 30, 0xdc, 5, 0, 0, 10, 64, 1, 2]);
        assert_eq!(CellLink::decode(&b[..CELL_LINK_SIZE - 1]), None);
        for (at, v) in [(0, 2), (1, 2), (2, 4), (3, 33), (6, 129)] {
            let mut bad = b;
            bad[at] = v;
            assert_eq!(CellLink::decode(&bad), None, "byte {at} = {v}");
        }
    }

    #[test]
    fn usage_round_trip() {
        let months = [
            UsageMonth {
                start_utc: 1_796_083_200,
                offset: 4 * 3600,
                partial: false,
                rx: 5 << 30,
                tx: 123,
            },
            UsageMonth {
                start_utc: 1_793_491_200,
                offset: 4 * 3600,
                partial: true,
                rx: 1,
                tx: u64::MAX,
            },
        ];
        let mut b = [0u8; USAGE_SIZE];
        let n = encode_usage(&months, &mut b);
        assert_eq!(n, 4 + 2 * 32);
        let (got, len) = decode_usage(&b[..n]).unwrap();
        assert_eq!(&got[..len], &months);
        assert_eq!(decode_usage(&b[..n - 1]), None);
        assert_eq!(encode_usage(&[], &mut b), 4);
        assert_eq!(decode_usage(&b[..4]).map(|m| m.1), Some(0));
        // more months than the record holds: the newest are kept
        assert_eq!(
            encode_usage(&[months[0]; USAGE_MONTHS + 2], &mut b),
            USAGE_SIZE
        );
        b[1] = USAGE_MONTHS as u8 + 1;
        assert_eq!(decode_usage(&b), None);
    }
}
