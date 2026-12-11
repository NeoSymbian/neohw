// SPDX-License-Identifier: Apache-2.0
//! NEONET.EXE (docs hardware/wifi.md W5, modem.md C10): the phone's IP stack, one [`net::Stack`] per interface.
//! - Wi-Fi: Ethernet frames over kernel HAL WlanLink 0x4e1f (op 3 the link, op 8 a received frame, op 9 a frame to
//!   send, op 10 wait for either, W7), an IPv4 address by DHCP once the link is connected.
//! - Cellular: bare IPv4/IPv6 packets over HAL CellLink 0x4e2b (the same ops 8-11), with the addresses MODEMD sends in
//!   NeoNet CELL_LINK; its bytes are counted per month into `C:\private\e0004001\usage.bin` (NeoNet USAGE).
//!
//! It serves the NeoNet API ([`net::proto`], 1.2) to SYSSTART, apps and MODEMD. A new socket goes to Wi-Fi when it
//! is up, else to the cellular link ([`net::route`]); its id says which, and it is aborted when that link goes.
//! WIFID and MODEMD start it; a second copy finds the server name taken and exits.
#![no_std]

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::future::Future;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use core::ops::ControlFlow;
use core::pin::{Pin, pin};
use core::task::{Context, Poll};
use e32::request::wait_for_request;
use e32::rt::{self, Either};
use e32::server::{self, Message, Server, Service};
use e32::sys::ipc::TVersion;
use e32::sys::ui::hal_function;
use e32::sys::{TPtr8, TRequestStatus};
use e32::{dprintln, time};
use net::proto::{
    ADDR_SIZE, Bearer, CELL_LINK_SIZE, CellLink, ENDPOINT6_SIZE, MAX_IO, MODEMD_SID, NAME, State,
    Status, Status6, USAGE_SIZE, VERSION_MAJOR, decode_any_endpoint, encode_addr, encode_usage,
    endpoint_for, err, family, op, split_port_arg,
};
use net::usage::Usage;
use net::{Iface, Lookup, MAX_SOCKETS, Query, Stack, route, socket_id, split_id};
use smoltcp::phy::{self, DeviceCapabilities, Medium};
use sys::cell_link;

const GROUP_VARIANT: i32 = 1;
const WLAN_LINK: i32 = 0x4e1f;
const PRNG: i32 = 0x4e23;
/// WlanLink op 3's state byte for "connected" (kernel TLink ELinkConnected)
const LINK_CONNECTED: u8 = 3;
const ETH_MAX: usize = 1514;
/// The largest IP packet CellLink moves, and the MTU when MODEMD gives none.
const IP_MAX: usize = 1500;
/// How often the link state is read.
const LINK_POLL_MS: u64 = 200;
/// How often the link is read while the kernel's op 10 tells us about link changes (a safety net only).
const LINK_POLL_EVENTS_MS: u64 = 1000;
/// Frames are polled this often while linked only when the kernel has no op 10 (older kernels).
const LINKED_POLL_MS: u64 = 2;
const IDLE_POLL_MS: u64 = 200;
/// The cellular count is written this often while it changes, and when the link goes down.
const USAGE_FLUSH_MS: u64 = 5 * 60 * 1000;
const USAGE_DIR: &str = "C:\\private\\e0004001\\";
const USAGE_FILE: &str = "usage.bin";
const KERR_ARGUMENT: i32 = -6;
const KERR_NOT_READY: i32 = -18;
const KERR_PATH_NOT_FOUND: i32 = -12;

/// One op of a link HAL (WlanLink or CellLink): a2 = a TDes8 the kernel reads (`input`) or fills.
fn hal_link(hal: i32, op: usize, buf: &mut [u8], input: bool) -> Result<usize, i32> {
    let mut des = if input {
        TPtr8::new_full(buf)
    } else {
        TPtr8::new(buf)
    };
    let des_ptr: *mut u8 = (&mut des as *mut TPtr8).cast();
    // SAFETY: the kernel reads or writes the TDes8 within its length/max length; a1 is only a number.
    let r = unsafe { hal_function(GROUP_VARIANT, hal, op as *mut u8, des_ptr) };
    if r < 0 { Err(r) } else { Ok(des.len()) }
}

/// One WlanLink op.
fn link(op: usize, buf: &mut [u8], input: bool) -> Result<usize, i32> {
    hal_link(WLAN_LINK, op, buf, input)
}

/// The link: `Some(our MAC)` while connected.
fn link_state() -> Option<[u8; 6]> {
    let mut b = [0u8; 29 + 64];
    let n = link(3, &mut b, false).ok()?;
    (n >= 20 && b[1] == LINK_CONNECTED).then(|| b[14..20].try_into().unwrap())
}

fn seed() -> u64 {
    let mut b = [0u8; 8];
    let mut des = TPtr8::new_full(&mut b);
    let des_ptr: *mut u8 = (&mut des as *mut TPtr8).cast();
    // SAFETY: the kernel fills the TDes8 to its current length.
    let r = unsafe { hal_function(GROUP_VARIANT, PRNG, des_ptr, core::ptr::null_mut()) };
    if r < 0 {
        return time::fast_counter() as u64 ^ time::millis() << 32; // no PRNG HAL (Syborg): good enough there
    }
    u64::from_le_bytes(b)
}

/// A link HAL's op 10 (WlanLink or CellLink) as a future: ready once a received frame waits or the link changed. If
/// the kernel refuses to arm it (Wi-Fi not up yet: tried again whenever the loop wakes; an older kernel or one without
/// the HAL: never), it stays pending and [`LinkEvent::works`] says to poll instead.
struct LinkEvent {
    hal: i32,
    armed: bool,
    /// The last arming's error (0: it took).
    refused: i32,
    status: TRequestStatus,
}

impl LinkEvent {
    fn new(hal: i32) -> Self {
        Self {
            hal,
            armed: false,
            refused: KERR_NOT_READY,
            status: TRequestStatus::pending(),
        }
    }

    /// The kernel takes our requests: no need to poll for frames.
    fn works(&self) -> bool {
        self.refused == 0
    }
}

impl Future for LinkEvent {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        // SAFETY: nothing is moved out; `status` stays put while the kernel holds its address (the future is pinned,
        // and Drop cancels and waits).
        let this = unsafe { self.get_unchecked_mut() };
        if !this.armed {
            if this.refused == KERR_ARGUMENT || this.refused == KERR_NOT_SUPPORTED {
                return Poll::Pending; // no op 10 (or no such HAL) in this kernel: the loop polls
            }
            this.status = TRequestStatus::pending();
            let s: *mut u8 = (&mut this.status as *mut TRequestStatus).cast();
            // SAFETY: the kernel keeps `s` until it completes or op 11 cancels it, both before `status` goes away.
            let r = unsafe { hal_function(GROUP_VARIANT, this.hal, 10 as *mut u8, s) };
            if r < 0 {
                this.refused = r;
                return Poll::Pending;
            }
            this.armed = true;
            this.refused = 0;
        }
        if this.status.is_pending() {
            return Poll::Pending;
        }
        this.armed = false;
        Poll::Ready(())
    }
}

impl Drop for LinkEvent {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: op 11 only completes our own request; a2 is unused.
            unsafe {
                hal_function(
                    GROUP_VARIANT,
                    self.hal,
                    11 as *mut u8,
                    core::ptr::null_mut(),
                )
            };
            wait_for_request(&self.status);
        }
    }
}

/// The Wi-Fi link as a smoltcp device: each receive pops one frame from the driver, each send queues one. On a board
/// without Wi-Fi (Syborg) it is a loopback interface instead (`looped`): what is sent comes back, at 127.0.0.1.
struct Wlan {
    rx: [u8; ETH_MAX],
    dropped: u32,
    looped: Option<VecDeque<Vec<u8>>>,
}

/// The loopback interface's MAC (locally administered).
const LOOP_MAC: [u8; 6] = [0x02, 0x4e, 0x53, 0x4c, 0x4f, 0x01];
/// The HAL's answer for a variant function the board doesn't have.
const KERR_NOT_SUPPORTED: i32 = -5;

struct Rx(Vec<u8>);
struct Tx<'a>(&'a mut u32, Option<&'a mut VecDeque<Vec<u8>>>);

impl phy::RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl phy::TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        if let Some(q) = self.1 {
            q.push_back(b); // loopback: it comes back on the next receive
        } else if link(9, &mut b, true).is_err() {
            *self.0 += 1; // the queue was full or the link went: TCP resends, DHCP/DNS retry
        }
        r
    }
}

impl phy::Device for Wlan {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: smoltcp::time::Instant) -> Option<(Rx, Tx<'_>)> {
        let frame = match &mut self.looped {
            Some(q) => q.pop_front()?,
            None => {
                let n = link(8, &mut self.rx, false).ok()?;
                self.rx[..n].to_vec()
            }
        };
        Some((Rx(frame), Tx(&mut self.dropped, self.looped.as_mut())))
    }

    fn transmit(&mut self, _: smoltcp::time::Instant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.dropped, self.looped.as_mut()))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = ETH_MAX;
        c
    }
}

/// The cellular link as a smoltcp device (bare IP packets, CellLink ops 8 and 9). Its bytes are counted here, once,
/// for the usage count.
struct Cell {
    rx: [u8; IP_MAX],
    mtu: usize,
    dropped: u32,
    rx_bytes: u64,
    tx_bytes: u64,
}

struct CellTx<'a>(&'a mut Cell);

impl phy::TxToken for CellTx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut b = vec![0u8; len];
        let r = f(&mut b);
        match hal_link(sys::CELL_LINK, cell_link::WRITE, &mut b, true) {
            Ok(_) => self.0.tx_bytes += len as u64,
            Err(_) => self.0.dropped += 1, // the queue was full or the link went: TCP resends, DNS retries
        }
        r
    }
}

impl Cell {
    /// Drop the queued packets (counted: the network sent them).
    fn drain(&mut self) {
        while let Ok(n) = hal_link(sys::CELL_LINK, cell_link::READ, &mut self.rx, false) {
            self.rx_bytes += n as u64;
        }
    }
}

impl phy::Device for Cell {
    type RxToken<'a> = Rx;
    type TxToken<'a> = CellTx<'a>;

    fn receive(&mut self, _: smoltcp::time::Instant) -> Option<(Rx, CellTx<'_>)> {
        let n = hal_link(sys::CELL_LINK, cell_link::READ, &mut self.rx, false).ok()?;
        self.rx_bytes += n as u64;
        let packet = self.rx[..n].to_vec();
        Some((Rx(packet), CellTx(self)))
    }

    fn transmit(&mut self, _: smoltcp::time::Instant) -> Option<CellTx<'_>> {
        Some(CellTx(self))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = self.mtu;
        c
    }
}

/// A request that waits for the network. Socket ids are the client's ([`socket_id`]: they carry their interface).
enum Wait {
    /// the lookup on that interface; `true`: a 1.2 client (an ADDR answer)
    /// The interface, the query, a 1.2 client, the name (for the failure log).
    Resolve(Iface, Query, bool, String),
    Connect(usize),
    Send(usize, Vec<u8>),
    Recv(usize),
    SendTo(usize, SocketAddr, Vec<u8>),
    RecvFrom(usize),
    Accept(usize),
}

struct Pending {
    session: u32,
    wait: Wait,
    msg: Message,
}

struct Daemon {
    dev: Wlan,
    /// Wi-Fi's stack, made when the link first comes up (its MAC is the station's).
    stack: Option<Stack>,
    linked: bool,
    next_link_ms: u64,
    /// The kernel's op 10 is armed: frames and link changes wake us, no polling.
    events: bool,
    shown: Status,
    cdev: Cell,
    /// The cellular stack, made at MODEMD's first CELL_LINK up.
    cell: Option<Stack>,
    /// CellLink's op 10 is armed.
    cell_events: bool,
    usage: Usage,
    /// `usage.bin` could not be read (not just missing): never overwrite it in this run.
    usage_frozen: bool,
    usage_saved_ms: u64,
    pending: Vec<Pending>,
    /// The session that opened each socket id (0 = free).
    owner: [u32; 2 * MAX_SOCKETS],
    next_session: u32,
    scratch: Vec<u8>,
}

/// The stack of `iface` (borrowing only the two stack fields, so the rest of the daemon stays usable).
fn pick<'a>(
    wifi: &'a mut Option<Stack>,
    cell: &'a mut Option<Stack>,
    iface: Iface,
) -> Option<&'a mut Stack> {
    match iface {
        Iface::WiFi => wifi.as_mut(),
        Iface::Cell => cell.as_mut(),
    }
}

impl Daemon {
    /// Follow the links, move frames, answer what can be answered: the ms until the next pump.
    fn pump(&mut self, now: u64) -> u64 {
        if self.dev.looped.is_some() {
            if self.stack.is_none() {
                let mut s = Stack::new(&mut self.dev, Some(LOOP_MAC), seed(), now);
                s.link_up();
                s.set_static([127, 0, 0, 1], 8);
                self.stack = Some(s);
                self.linked = true;
                dprintln!("[neonet] no Wi-Fi here: a loopback interface at 127.0.0.1");
            }
        } else if now >= self.next_link_ms {
            self.next_link_ms = now
                + if self.events {
                    LINK_POLL_EVENTS_MS
                } else {
                    LINK_POLL_MS
                };
            let mac = link_state();
            if mac.is_some() != self.linked {
                self.linked = mac.is_some();
                dprintln!("[neonet] link {}", if self.linked { "up" } else { "down" });
                match (mac, &mut self.stack) {
                    (Some(_), Some(s)) => s.link_up(),
                    (Some(mac), None) => {
                        let mut s = Stack::new(&mut self.dev, Some(mac), seed(), now);
                        s.link_up();
                        self.stack = Some(s);
                    }
                    (None, Some(s)) => s.link_down(),
                    (None, None) => {}
                }
            }
        }
        let mut wait = IDLE_POLL_MS;
        if let Some(stack) = &mut self.stack {
            let delay = stack.poll(now, &mut self.dev);
            let status = stack.status();
            if status != self.shown {
                self.shown = status;
                let (ip, gw) = (status.ip, status.gateway);
                dprintln!(
                    "[neonet] Wi-Fi {:?}: {}.{}.{}.{}/{} gateway {}.{}.{}.{} ({} frames not sent)",
                    status.state,
                    ip[0],
                    ip[1],
                    ip[2],
                    ip[3],
                    status.prefix,
                    gw[0],
                    gw[1],
                    gw[2],
                    gw[3],
                    self.dev.dropped
                );
            }
            wait = if self.dev.looped.as_ref().is_some_and(|q| !q.is_empty()) {
                0 // looped frames wait: at once
            } else if self.linked && !self.events {
                delay.min(LINKED_POLL_MS)
            } else if self.linked {
                delay
            } else {
                IDLE_POLL_MS
            };
        }
        match &mut self.cell {
            Some(cell) if cell.status().state != State::Down => {
                let delay = cell.poll(now, &mut self.cdev);
                wait = wait.min(if self.cell_events {
                    delay
                } else {
                    delay.min(LINKED_POLL_MS)
                });
            }
            // no stack reads the queue (before MODEMD's first CELL_LINK, after a down, a restarted NEONET): empty it,
            // or the kernel completes every op 10 at once and the loop spins
            _ if self.cell_events => self.cdev.drain(),
            _ => {}
        }
        self.count_usage(now);
        self.finish_ready(now);
        wait
    }

    /// Move the cellular device's byte counts into this month's bucket, and save it every [`USAGE_FLUSH_MS`].
    fn count_usage(&mut self, now: u64) {
        let (rx, tx) = (self.cdev.rx_bytes, self.cdev.tx_bytes);
        if rx | tx != 0 {
            (self.cdev.rx_bytes, self.cdev.tx_bytes) = (0, 0);
            let (utc, offset) = time::utc_now();
            self.usage.add(utc, offset, rx, tx);
        }
        if now.saturating_sub(self.usage_saved_ms) >= USAGE_FLUSH_MS {
            self.save_usage(now);
        }
    }

    /// Write `usage.bin` if it changed (a temporary file renamed over it: a cut never loses it). Nothing is written
    /// before anything was counted, so a phone that never used cellular data has no file.
    fn save_usage(&mut self, now: u64) {
        self.usage_saved_ms = now;
        if !self.usage.dirty || self.usage_frozen || self.usage.months().is_empty() {
            return;
        }
        if let Err(e) = sys::replace_private(USAGE_DIR, USAGE_FILE, &self.usage.encode()) {
            self.usage.dirty = true;
            dprintln!("[neonet] saving the data usage failed ({})", e);
        }
    }

    /// MODEMD's CELL_LINK: the cellular link came up with these addresses, or went down.
    fn cell_link(&mut self, link: CellLink, now: u64) -> i32 {
        if !link.up {
            if let Some(cell) = &mut self.cell
                && cell.status().state != State::Down
            {
                cell.link_down(); // its connections are aborted; listeners and UDP sockets stay
                dprintln!("[neonet] cellular down");
            }
            self.save_usage(now);
            return 0;
        }
        if link.v4.is_none() && link.v6.is_none() {
            return err::ARGUMENT;
        }
        self.cdev.mtu = match usize::from(link.mtu) {
            0 => IP_MAX,
            m => m.clamp(576, IP_MAX),
        };
        let cdev = &mut self.cdev;
        let cell = self
            .cell
            .get_or_insert_with(|| Stack::new(cdev, None, seed(), now));
        cell.set_link(cdev, now, link.v4, link.v6);
        let v4 = link.v4.map_or([0; 4], |v| v.ip);
        dprintln!(
            "[neonet] cellular up: {}.{}.{}.{}, IPv6 {}, MTU {}",
            v4[0],
            v4[1],
            v4[2],
            v4[3],
            if link.v6.is_some() { "yes" } else { "no" },
            cdev.mtu
        );
        0
    }

    /// STATUS: the bearer new sockets use (Wi-Fi when it has an address, else cellular) and its IPv4 lease, else
    /// Wi-Fi's state with no bearer.
    fn status(&self) -> Status {
        let up = |s: &Option<Stack>| {
            s.as_ref()
                .map(Stack::status)
                .filter(|s| s.state == State::Up)
        };
        if let Some(s) = up(&self.stack) {
            Status {
                bearer: Bearer::WiFi,
                ..s
            }
        } else if let Some(s) = up(&self.cell) {
            Status {
                bearer: Bearer::Cellular,
                ..s
            }
        } else {
            self.stack.as_ref().map_or(Status::default(), Stack::status)
        }
    }

    /// Complete every waiting request the network can now answer.
    fn finish_ready(&mut self, now: u64) {
        for p in core::mem::take(&mut self.pending) {
            if let Some(p) = self.try_finish(p, now) {
                self.pending.push(p);
            }
        }
    }

    /// Answer `p` if it can be: `Some(p)` if it still waits (never drop it: a dropped Message completes with
    /// KErrGeneral).
    fn try_finish(&mut self, mut p: Pending, now: u64) -> Option<Pending> {
        let (iface, local) = match &p.wait {
            Wait::Resolve(iface, ..) => (*iface, 0),
            Wait::Connect(id)
            | Wait::Send(id, _)
            | Wait::Recv(id)
            | Wait::SendTo(id, _, _)
            | Wait::RecvFrom(id)
            | Wait::Accept(id) => split_id(*id)?, // ids are checked when they arrive
        };
        let Some(stack) = pick(&mut self.stack, &mut self.cell, iface) else {
            p.msg.complete(err::NOT_READY);
            return None;
        };
        // a stack that is not up is not polled, so its lookup would wait forever
        if stack.status().state != State::Up
            && let Wait::Resolve(_, q, ..) = p.wait
        {
            stack.resolve_cancel(q);
            p.msg.complete(err::NOT_READY);
            return None;
        }
        match &mut p.wait {
            Wait::Resolve(_, q, v12, name) => match stack.resolve_result(q) {
                None => return Some(p), // still resolving
                Some(Ok(ip)) => reply_addr(p.msg, ip, *v12),
                Some(Err(e)) => {
                    // at most 200 bytes of the name: debug output over 256 bytes faults the kernel
                    dprintln!(
                        "[neonet] lookup {} failed ({})",
                        name.get(..name.len().min(200)).unwrap_or("?"),
                        e
                    );
                    p.msg.complete(e)
                }
            },
            &mut Wait::Connect(id) => match stack.connected(local) {
                None => return Some(p), // still connecting
                Some(Ok(())) => p.msg.complete(id as i32),
                Some(Err(e)) => {
                    stack.close(local, now);
                    self.owner[id] = 0;
                    p.msg.complete(e);
                }
            },
            Wait::Send(_, data) => match stack.send(local, data) {
                Ok(0) => return Some(p),
                Ok(n) => p.msg.complete(n as i32),
                Err(e) => p.msg.complete(e),
            },
            Wait::Recv(_) => {
                let max = p.msg.des_max_len(1).unwrap_or(0).min(MAX_IO);
                self.scratch.resize(max, 0);
                match stack.recv(local, &mut self.scratch) {
                    None => return Some(p), // nothing yet
                    Some(Ok(n)) => {
                        let data = &self.scratch[..n];
                        match p.msg.write8(1, data, 0) {
                            Ok(()) => p.msg.complete(n as i32),
                            Err(e) => p.msg.complete(e),
                        }
                    }
                    Some(Err(e)) => p.msg.complete(e),
                }
            }
            Wait::SendTo(_, to, data) => match stack.send_to(local, *to, data) {
                Ok(0) => return Some(p),
                Ok(n) => p.msg.complete(n as i32),
                Err(e) => p.msg.complete(e),
            },
            Wait::RecvFrom(_) => {
                let max = p.msg.des_max_len(1).unwrap_or(0).min(MAX_IO);
                self.scratch.resize(max, 0);
                match stack.recv_from(local, &mut self.scratch) {
                    None => return Some(p),
                    Some(Ok((n, from))) => {
                        let room = p.msg.des_max_len(2).unwrap_or(0);
                        let r = match endpoint_for(from, room) {
                            // an IPv6 sender for a 1.1 client: the datagram is gone
                            None => Err(err::NOT_SUPPORTED),
                            Some((e, len)) => p
                                .msg
                                .write8(1, &self.scratch[..n], 0)
                                .and_then(|()| p.msg.write8(2, &e[..len], 0)),
                        };
                        p.msg.complete(r.map_or_else(|e| e, |()| n as i32));
                    }
                    Some(Err(e)) => p.msg.complete(e),
                }
            }
            Wait::Accept(_) => match stack.accept(local) {
                None => return Some(p),
                Some(Ok((conn, peer))) => {
                    let id = socket_id(iface, conn);
                    let room = p.msg.des_max_len(1).unwrap_or(0);
                    let r = endpoint_for(peer, room)
                        .ok_or(err::NOT_SUPPORTED)
                        .and_then(|(e, len)| p.msg.write8(1, &e[..len], 0));
                    match r {
                        Ok(()) => {
                            self.owner[id] = p.session;
                            p.msg.complete(id as i32);
                        }
                        Err(e) => {
                            stack.close(conn, now);
                            p.msg.complete(e);
                        }
                    }
                }
                Some(Err(e)) => p.msg.complete(e),
            },
        }
        None
    }

    /// A socket id `msg` names, if `session` owns it.
    fn owned(&self, session: u32, msg: &Message) -> Option<usize> {
        let id = usize::try_from(msg.int(0)).ok()?;
        (id < self.owner.len() && self.owner[id] == session).then_some(id)
    }

    fn wait(&mut self, session: u32, wait: Wait, msg: Message) {
        self.pending.push(Pending { session, wait, msg });
        self.finish_ready(time::millis());
    }

    /// Open a socket on the interface [`route`] picks for `family`: its client id, owned by `session`.
    fn open(
        &mut self,
        session: u32,
        family: u8,
        f: impl FnOnce(&mut Stack) -> Result<usize, i32>,
    ) -> Result<usize, i32> {
        let iface = route(self.stack.as_ref(), self.cell.as_ref(), family).ok_or(err::NOT_READY)?;
        let stack = pick(&mut self.stack, &mut self.cell, iface).ok_or(err::NOT_READY)?;
        let id = socket_id(iface, f(stack)?);
        self.owner[id] = session;
        Ok(id)
    }
}

/// RESOLVE's answer: an ADDR for a 1.2 client, 4 bytes of IPv4 for a 1.1 one.
fn reply_addr(msg: Message, ip: IpAddr, v12: bool) {
    let r = match ip {
        _ if v12 => msg.write8(1, &encode_addr(ip), 0),
        IpAddr::V4(a) => msg.write8(1, &a.octets(), 0),
        IpAddr::V6(_) => Err(err::NOT_SUPPORTED),
    };
    msg.complete(r.map_or_else(|e| e, |()| 0));
}

fn write_out(msg: Message, data: &[u8]) {
    match msg.write8(0, data, 0) {
        Ok(()) => msg.complete(0),
        Err(e) => msg.complete(e),
    }
}

impl Service for Daemon {
    type Session = u32;

    fn connect(&mut self, version: TVersion) -> Result<u32, i32> {
        if version.major != VERSION_MAJOR {
            return Err(err::NOT_SUPPORTED);
        }
        self.next_session = self.next_session.wrapping_add(1).max(1);
        Ok(self.next_session)
    }

    fn message(&mut self, session: &mut u32, msg: Message) {
        let session = *session;
        let f = msg.function();
        match f {
            op::STATUS => write_out(msg, &self.status().encode()),
            op::STATUS6 => {
                let s = self
                    .cell
                    .as_ref()
                    .map_or(Status6::default(), Stack::status6);
                write_out(msg, &s.encode());
            }
            op::USAGE => {
                let (utc, offset) = time::utc_now();
                self.usage.add(utc, offset, 0, 0); // a new month shows even before its first byte
                let mut b = [0u8; USAGE_SIZE];
                let n = encode_usage(self.usage.months(), &mut b);
                write_out(msg, &b[..n]);
            }
            op::CELL_LINK => {
                if msg.client_sid() != MODEMD_SID {
                    return msg.complete(err::PERMISSION_DENIED);
                }
                let link = match msg.des_len(0) {
                    Ok(CELL_LINK_SIZE) => msg.read8_vec(0).ok().and_then(|b| CellLink::decode(&b)),
                    _ => None,
                };
                match link {
                    Some(link) => {
                        let r = self.cell_link(link, time::millis());
                        msg.complete(r);
                    }
                    None => msg.complete(err::ARGUMENT),
                }
            }
            op::RESOLVE => {
                let name = match msg.read8_vec(0) {
                    Ok(n) if !n.is_empty() && n.len() <= 255 => n,
                    _ => return msg.complete(err::ARGUMENT),
                };
                let Ok(name) = core::str::from_utf8(&name) else {
                    return msg.complete(err::ARGUMENT);
                };
                // a 1.1 client's 4-byte buffer takes only IPv4; a 1.2 client names the family it wants
                let v12 = msg.des_max_len(1).unwrap_or(0) >= ADDR_SIZE;
                let want = if v12 {
                    match u8::try_from(msg.int(2)) {
                        Ok(f @ (family::ANY | family::V4 | family::V6)) => f,
                        _ => return msg.complete(err::ARGUMENT),
                    }
                } else {
                    family::V4
                };
                let Some(iface) = route(self.stack.as_ref(), self.cell.as_ref(), want) else {
                    return msg.complete(err::NOT_READY);
                };
                let Some(stack) = pick(&mut self.stack, &mut self.cell, iface) else {
                    return msg.complete(err::NOT_READY);
                };
                match stack.resolve(name, want) {
                    Ok(Lookup::Ip(ip)) => reply_addr(msg, ip, v12),
                    Ok(Lookup::Query(q)) => {
                        self.wait(session, Wait::Resolve(iface, q, v12, name.into()), msg)
                    }
                    Err(e) => msg.complete(e),
                }
            }
            op::CONNECT => {
                let Some((port, fam)) = split_port_arg(msg.int(1)) else {
                    return msg.complete(err::ARGUMENT);
                };
                let ip: IpAddr = if fam == family::V6 {
                    let mut a = [0u8; 16];
                    match msg.read8(2, &mut a, 0) {
                        Ok(16) => Ipv6Addr::from(a).into(),
                        _ => return msg.complete(err::ARGUMENT),
                    }
                } else {
                    Ipv4Addr::from(msg.int(0) as u32).into()
                };
                match self.open(session, fam, |s| s.connect(SocketAddr::new(ip, port))) {
                    Ok(id) => self.wait(session, Wait::Connect(id), msg),
                    Err(e) => msg.complete(e),
                }
            }
            op::SEND => {
                let Some(id) = self.owned(session, &msg) else {
                    return msg.complete(err::ARGUMENT);
                };
                match msg.des_len(1) {
                    Ok(n) if n <= MAX_IO => {}
                    _ => return msg.complete(err::ARGUMENT),
                }
                match msg.read8_vec(1) {
                    Ok(data) => self.wait(session, Wait::Send(id, data), msg),
                    Err(e) => msg.complete(e),
                }
            }
            op::RECV => match self.owned(session, &msg) {
                Some(id) => self.wait(session, Wait::Recv(id), msg),
                None => msg.complete(err::ARGUMENT),
            },
            op::CLOSE => {
                if let Some(id) = self.owned(session, &msg) {
                    self.close(id);
                }
                msg.complete(0);
            }
            op::UDP_OPEN | op::LISTEN => {
                let Ok(port) = u16::try_from(msg.int(0)) else {
                    return msg.complete(err::ARGUMENT);
                };
                let r = self.open(session, family::ANY, |s| {
                    if f == op::LISTEN {
                        s.listen(port)
                    } else {
                        s.udp_open(port)
                    }
                });
                msg.complete(r.map_or_else(|e| e, |id| id as i32));
            }
            op::SEND_TO => {
                let Some(id) = self.owned(session, &msg) else {
                    return msg.complete(err::ARGUMENT);
                };
                match msg.des_len(1) {
                    Ok(n) if n <= MAX_IO => {}
                    _ => return msg.complete(err::ARGUMENT),
                }
                let to = match msg.des_len(2) {
                    Ok(n) if n <= ENDPOINT6_SIZE => {
                        msg.read8_vec(2).ok().and_then(|b| decode_any_endpoint(&b))
                    }
                    _ => None,
                };
                let Some(to) = to else {
                    return msg.complete(err::ARGUMENT);
                };
                match msg.read8_vec(1) {
                    Ok(data) => self.wait(session, Wait::SendTo(id, to, data), msg),
                    Err(e) => msg.complete(e),
                }
            }
            op::RECV_FROM => match self.owned(session, &msg) {
                Some(id) => self.wait(session, Wait::RecvFrom(id), msg),
                None => msg.complete(err::ARGUMENT),
            },
            op::ACCEPT => match self.owned(session, &msg) {
                Some(id) => self.wait(session, Wait::Accept(id), msg),
                None => msg.complete(err::ARGUMENT),
            },
            _ => msg.complete(err::NOT_SUPPORTED),
        }
    }

    fn disconnect(&mut self, session: u32) -> ControlFlow<()> {
        for p in core::mem::take(&mut self.pending) {
            if p.session != session {
                self.pending.push(p);
                continue;
            }
            let Pending { wait, msg, .. } = p;
            if let Wait::Resolve(iface, q, ..) = wait
                && let Some(s) = pick(&mut self.stack, &mut self.cell, iface)
            {
                s.resolve_cancel(q);
            }
            msg.complete(err::CANCEL);
        }
        for id in 0..self.owner.len() {
            if self.owner[id] == session {
                self.close(id);
            }
        }
        ControlFlow::Continue(())
    }
}

impl Daemon {
    /// Close socket `id`: its waiting requests end with `KErrCancel`.
    fn close(&mut self, id: usize) {
        for p in core::mem::take(&mut self.pending) {
            match p.wait {
                Wait::Connect(i)
                | Wait::Send(i, _)
                | Wait::Recv(i)
                | Wait::SendTo(i, _, _)
                | Wait::RecvFrom(i)
                | Wait::Accept(i)
                    if i == id =>
                {
                    p.msg.complete(err::CANCEL)
                }
                _ => self.pending.push(p),
            }
        }
        if let Some((iface, local)) = split_id(id)
            && let Some(s) = pick(&mut self.stack, &mut self.cell, iface)
        {
            s.close(local, time::millis());
        }
        self.owner[id] = 0;
    }
}

/// `usage.bin`, and whether it must not be overwritten (it is there but could not be read).
fn load_usage() -> (Usage, bool) {
    let path = alloc::format!("{USAGE_DIR}{USAGE_FILE}");
    match sys::load_private(&path, 8 + USAGE_SIZE) {
        Ok(b) => (Usage::load(Some(&b)), false),
        Err(err::NOT_FOUND | KERR_PATH_NOT_FOUND) => (Usage::load(None), false),
        Err(e) => {
            dprintln!(
                "[neonet] data usage unreadable ({}): not counted on C: this run",
                e
            );
            (Usage::load(None), true)
        }
    }
}

fn main() -> i32 {
    let server = match Server::create(NAME) {
        Ok(s) => s,
        Err(e) => {
            dprintln!("[neonet] already running ({}): exiting", e);
            return 0;
        }
    };
    dprintln!("[neonet] start: serving {} (API {})", NAME, VERSION_MAJOR);
    // ESOCK's CommsDat records (docs hardware/wifi.md W5a), if the ROM has ESOCK; NEOCDB writes them once and exits
    match e32::process::Process::spawn("NEOCDB.EXE", "") {
        Ok(p) => {
            p.resume();
            dprintln!("[neonet] NEOCDB started");
        }
        Err(e) => dprintln!("[neonet] no NEOCDB ({}): no ESOCK set-up", e),
    }
    let mut probe = [0u8; 29 + 64];
    let wifi = link(3, &mut probe, false) != Err(KERR_NOT_SUPPORTED);
    let (usage, usage_frozen) = load_usage();
    let mut d = Daemon {
        dev: Wlan {
            rx: [0; ETH_MAX],
            dropped: 0,
            looped: (!wifi).then(VecDeque::new),
        },
        stack: None,
        linked: false,
        next_link_ms: 0,
        events: false,
        shown: Status::default(),
        cdev: Cell {
            rx: [0; IP_MAX],
            mtu: IP_MAX,
            dropped: 0,
            rx_bytes: 0,
            tx_bytes: 0,
        },
        cell: None,
        cell_events: false,
        usage,
        usage_frozen,
        usage_saved_ms: time::millis(),
        pending: Vec::new(),
        owner: [0; 2 * MAX_SOCKETS],
        next_session: 0,
        scratch: Vec::new(),
    };
    rt::block_on(async {
        let mut receive = pin!(server.receive());
        let mut event = pin!(LinkEvent::new(WLAN_LINK));
        let mut cell_event = pin!(LinkEvent::new(sys::CELL_LINK));
        loop {
            let wait_ms = d.pump(time::millis()).max(1);
            let events = rt::select(event.as_mut(), cell_event.as_mut());
            let wait = rt::select(events, time::delay((wait_ms * 1000) as i32));
            match rt::select(receive.as_mut(), wait).await {
                Either::Left(Ok(msg)) => {
                    receive.set(server.receive());
                    let _ = server::dispatch(&mut d, msg);
                }
                Either::Left(Err(e)) => {
                    dprintln!("[neonet] receive failed ({}): exiting", e);
                    return e;
                }
                Either::Right(Either::Left(Either::Left(()))) => d.next_link_ms = 0, // a frame or a link change: look now
                Either::Right(Either::Left(Either::Right(()))) => {} // a cellular packet or link change: pump polls
                Either::Right(Either::Right(())) => {}
            }
            if event.works() != d.events {
                d.events = event.works();
                dprintln!(
                    "[neonet] link events {}",
                    if d.events { "on" } else { "off: polling" }
                );
            }
            d.cell_events = cell_event.works();
        }
    })
}

e32::main!(main);
