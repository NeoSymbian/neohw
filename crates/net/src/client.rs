// SPDX-License-Identifier: Apache-2.0
//! The client side of the NeoNet API ([`crate::proto`]): a session with NEONET.EXE, name lookups, TCP streams and
//! listeners, UDP sockets.
//! Calls block the calling thread until the server answers (a RECV until data arrives), so a UI keeps them off its
//! own thread, except [`Net::status`], which never waits.
//!
//! ```ignore
//! let net = Net::connect()?;
//! let ip = net.resolve("connectivitycheck.gstatic.com")?;
//! let mut s = net.tcp_connect(ip, 80)?;
//! s.write_all(b"GET /generate_204 HTTP/1.1\r\nHost: connectivitycheck.gstatic.com\r\nConnection: close\r\n\r\n")?;
//! let n = s.read(&mut buf)?; // 0: the server closed
//! ```

use crate::Endpoint;
use crate::proto::{
    ADDR_SIZE, CELL_LINK_SIZE, CellLink, ENDPOINT_SIZE, ENDPOINT6_SIZE, MAX_IO, NAME, STATUS_SIZE,
    STATUS6_SIZE, Status, Status6, USAGE_MONTHS, USAGE_SIZE, UsageMonth, VERSION_MAJOR,
    VERSION_MINOR, decode_addr, decode_any_endpoint, decode_endpoint, decode_usage,
    encode_endpoint, encode_endpoint6, err, family, op, port_arg,
};
use core::net::{IpAddr, SocketAddr};
use e32::ipc::{Session, TIpcArgs, TVersion};
use e32::sys::{TPtr8, TPtrC8};

/// A session with NeoNet. Bound to the thread that connected.
pub struct Net(Session);

impl Net {
    /// Connect to NEONET.EXE (`KErrNotFound` until it runs).
    pub fn connect() -> Result<Self, i32> {
        let v = TVersion {
            major: VERSION_MAJOR,
            minor: VERSION_MINOR,
            build: 0,
        };
        Session::connect(NAME, v).map(Net)
    }

    /// The network's state and lease.
    pub fn status(&self) -> Result<Status, i32> {
        let mut b = [0u8; STATUS_SIZE];
        let mut d = TPtr8::new(&mut b);
        let mut a = TIpcArgs::new();
        a.des8(0, &mut d);
        self.0.send_receive(op::STATUS, &a)?;
        let n = d.len();
        Status::decode(&b[..n]).ok_or(err::GENERAL)
    }

    /// The IPv4 address of `name` (a host name or a dotted address), through DNS.
    pub fn resolve(&self, name: &str) -> Result<[u8; 4], i32> {
        let n = TPtrC8::new(name.as_bytes());
        let mut ip = [0u8; 4];
        let mut d = TPtr8::new(&mut ip);
        let mut a = TIpcArgs::new();
        a.desc8(0, &n).des8(1, &mut d);
        self.0.send_receive(op::RESOLVE, &a)?;
        if d.len() != 4 {
            return Err(err::GENERAL);
        }
        Ok(ip)
    }

    /// (1.2) The cellular link's IPv6 address (`KErrNotSupported` from a 1.1 server).
    pub fn status6(&self) -> Result<Status6, i32> {
        let mut b = [0u8; STATUS6_SIZE];
        let mut d = TPtr8::new(&mut b);
        let mut a = TIpcArgs::new();
        a.des8(0, &mut d);
        self.0.send_receive(op::STATUS6, &a)?;
        let n = d.len();
        Status6::decode(&b[..n]).ok_or(err::GENERAL)
    }

    /// (1.2) The address of `name` of the [`family`] wanted ([`family::ANY`]: IPv4 when it has both).
    pub fn resolve_ip(&self, name: &str, family: u8) -> Result<IpAddr, i32> {
        let n = TPtrC8::new(name.as_bytes());
        let mut ip = [0u8; ADDR_SIZE];
        let mut d = TPtr8::new(&mut ip);
        let mut a = TIpcArgs::new();
        a.desc8(0, &n).des8(1, &mut d).int(2, i32::from(family));
        self.0.send_receive(op::RESOLVE, &a)?;
        let n = d.len();
        decode_addr(&ip[..n]).ok_or(err::GENERAL)
    }

    /// (1.2) [`Net::tcp_connect`] to an IPv4 or IPv6 address.
    pub fn tcp_connect_to(&self, to: SocketAddr) -> Result<TcpStream<'_>, i32> {
        let ip6 = match to.ip() {
            IpAddr::V4(_) => [0; 16],
            IpAddr::V6(ip) => ip.octets(),
        };
        let addr = TPtrC8::new(&ip6);
        let mut a = TIpcArgs::new();
        match to.ip() {
            IpAddr::V4(ip) => a
                .int(0, u32::from(ip) as i32)
                .int(1, port_arg(to.port(), family::V4)),
            IpAddr::V6(_) => a
                .int(0, 0)
                .int(1, port_arg(to.port(), family::V6))
                .desc8(2, &addr),
        };
        let id = self.0.send_receive(op::CONNECT, &a)?;
        Ok(TcpStream { net: self, id })
    }

    /// (1.2, MODEMD only) Tell NEONET the cellular link's state and addresses.
    pub fn cell_link(&self, link: &CellLink) -> Result<(), i32> {
        let b: [u8; CELL_LINK_SIZE] = link.encode();
        let d = TPtrC8::new(&b);
        let mut a = TIpcArgs::new();
        a.desc8(0, &d);
        self.0.send_receive(op::CELL_LINK, &a).map(drop)
    }

    /// (1.2) The cellular data used per month, newest (the current month) first, and how many months there are.
    pub fn usage(&self) -> Result<([UsageMonth; USAGE_MONTHS], usize), i32> {
        let mut b = [0u8; USAGE_SIZE];
        let mut d = TPtr8::new(&mut b);
        let mut a = TIpcArgs::new();
        a.des8(0, &mut d);
        self.0.send_receive(op::USAGE, &a)?;
        let n = d.len();
        decode_usage(&b[..n]).ok_or(err::GENERAL)
    }

    /// Open a TCP connection; returns once it is established (or failed: `KErrCouldNotConnect`, `KErrNotReady`
    /// without an address).
    pub fn tcp_connect(&self, ip: [u8; 4], port: u16) -> Result<TcpStream<'_>, i32> {
        let mut a = TIpcArgs::new();
        a.int(0, u32::from_be_bytes(ip) as i32).int(1, port as i32);
        let id = self.0.send_receive(op::CONNECT, &a)?;
        Ok(TcpStream { net: self, id })
    }

    /// Listen for TCP connections on `port`.
    pub fn tcp_listen(&self, port: u16) -> Result<TcpListener<'_>, i32> {
        let mut a = TIpcArgs::new();
        a.int(0, port as i32);
        let id = self.0.send_receive(op::LISTEN, &a)?;
        Ok(TcpListener { net: self, id })
    }

    /// A UDP socket on `port` (0: any free one).
    pub fn udp_open(&self, port: u16) -> Result<UdpSocket<'_>, i32> {
        let mut a = TIpcArgs::new();
        a.int(0, port as i32);
        let id = self.0.send_receive(op::UDP_OPEN, &a)?;
        Ok(UdpSocket { net: self, id })
    }

    fn close(&self, id: i32) {
        let mut a = TIpcArgs::new();
        a.int(0, id);
        let _ = self.0.send_receive(op::CLOSE, &a);
    }
}

/// A listening TCP socket of a [`Net`] session; dropping it closes it.
pub struct TcpListener<'a> {
    net: &'a Net,
    id: i32,
}

impl<'a> TcpListener<'a> {
    /// Wait for the next connection: it and the peer's address.
    pub fn accept(&self) -> Result<(TcpStream<'a>, Endpoint), i32> {
        let mut peer = [0u8; ENDPOINT_SIZE];
        let mut d = TPtr8::new(&mut peer);
        let mut a = TIpcArgs::new();
        a.int(0, self.id).des8(1, &mut d);
        let id = self.net.0.send_receive(op::ACCEPT, &a)?;
        let peer = decode_endpoint(&peer).ok_or(err::GENERAL)?;
        Ok((TcpStream { net: self.net, id }, peer))
    }
}

impl<'a> TcpListener<'a> {
    /// (1.2) [`TcpListener::accept`] with an IPv4 or IPv6 peer.
    pub fn accept_from(&self) -> Result<(TcpStream<'a>, SocketAddr), i32> {
        let mut peer = [0u8; ENDPOINT6_SIZE];
        let mut d = TPtr8::new(&mut peer);
        let mut a = TIpcArgs::new();
        a.int(0, self.id).des8(1, &mut d);
        let id = self.net.0.send_receive(op::ACCEPT, &a)?;
        let stream = TcpStream { net: self.net, id };
        let n = d.len();
        Ok((stream, decode_any_endpoint(&peer[..n]).ok_or(err::GENERAL)?))
    }
}

impl Drop for TcpListener<'_> {
    fn drop(&mut self) {
        self.net.close(self.id);
    }
}

/// A UDP socket of a [`Net`] session; dropping it closes it.
pub struct UdpSocket<'a> {
    net: &'a Net,
    id: i32,
}

impl UdpSocket<'_> {
    /// Send one datagram (<= [`MAX_IO`] bytes) to `to`, waiting while the send buffer is full.
    pub fn send_to(&self, data: &[u8], to: Endpoint) -> Result<usize, i32> {
        if data.len() > MAX_IO {
            return Err(err::OVERFLOW);
        }
        let addr = encode_endpoint(to.0, to.1);
        let (data, addr) = (TPtrC8::new(data), TPtrC8::new(&addr));
        let mut a = TIpcArgs::new();
        a.int(0, self.id).desc8(1, &data).desc8(2, &addr);
        self.net.0.send_receive(op::SEND_TO, &a).map(|n| n as usize)
    }

    /// Wait for the next datagram: its length and sender (`KErrOverflow` if `buf` was too small: it is gone).
    pub fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, Endpoint), i32> {
        let max = buf.len().min(MAX_IO);
        let mut from = [0u8; ENDPOINT_SIZE];
        let mut d = TPtr8::new(&mut buf[..max]);
        let mut f = TPtr8::new(&mut from);
        let mut a = TIpcArgs::new();
        a.int(0, self.id).des8(1, &mut d).des8(2, &mut f);
        let n = self.net.0.send_receive(op::RECV_FROM, &a)?;
        Ok((n as usize, decode_endpoint(&from).ok_or(err::GENERAL)?))
    }
}

impl UdpSocket<'_> {
    /// (1.2) [`UdpSocket::send_to`] an IPv4 or IPv6 address.
    pub fn send_to_addr(&self, data: &[u8], to: SocketAddr) -> Result<usize, i32> {
        if data.len() > MAX_IO {
            return Err(err::OVERFLOW);
        }
        let addr = encode_endpoint6(to);
        let (data, addr) = (TPtrC8::new(data), TPtrC8::new(&addr));
        let mut a = TIpcArgs::new();
        a.int(0, self.id).desc8(1, &data).desc8(2, &addr);
        self.net.0.send_receive(op::SEND_TO, &a).map(|n| n as usize)
    }

    /// (1.2) [`UdpSocket::recv_from`] with an IPv4 or IPv6 sender.
    pub fn recv_from_addr(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), i32> {
        let max = buf.len().min(MAX_IO);
        let mut from = [0u8; ENDPOINT6_SIZE];
        let mut d = TPtr8::new(&mut buf[..max]);
        let mut f = TPtr8::new(&mut from);
        let mut a = TIpcArgs::new();
        a.int(0, self.id).des8(1, &mut d).des8(2, &mut f);
        let n = self.net.0.send_receive(op::RECV_FROM, &a)?;
        let len = f.len();
        Ok((
            n as usize,
            decode_any_endpoint(&from[..len]).ok_or(err::GENERAL)?,
        ))
    }
}

impl Drop for UdpSocket<'_> {
    fn drop(&mut self) {
        self.net.close(self.id);
    }
}

/// A TCP connection of a [`Net`] session; dropping it closes it.
pub struct TcpStream<'a> {
    net: &'a Net,
    id: i32,
}

impl TcpStream<'_> {
    /// Queue some of `data`: the bytes taken (waits while the send buffer is full).
    pub fn write(&mut self, data: &[u8]) -> Result<usize, i32> {
        let chunk = TPtrC8::new(&data[..data.len().min(MAX_IO)]);
        let mut a = TIpcArgs::new();
        a.int(0, self.id).desc8(1, &chunk);
        self.net.0.send_receive(op::SEND, &a).map(|n| n as usize)
    }

    pub fn write_all(&mut self, mut data: &[u8]) -> Result<(), i32> {
        while !data.is_empty() {
            let n = self.write(data)?;
            data = &data[n..];
        }
        Ok(())
    }

    /// Read into `buf`, waiting until something arrives: the bytes read, 0 once the peer closed.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, i32> {
        let max = buf.len().min(MAX_IO);
        let mut d = TPtr8::new(&mut buf[..max]);
        let mut a = TIpcArgs::new();
        a.int(0, self.id).des8(1, &mut d);
        self.net.0.send_receive(op::RECV, &a).map(|n| n as usize)
    }
}

impl Drop for TcpStream<'_> {
    fn drop(&mut self) {
        self.net.close(self.id);
    }
}
