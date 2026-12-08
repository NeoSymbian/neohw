// SPDX-License-Identifier: Apache-2.0
//! Node-1 QRTR router and firmware support services.
#![cfg_attr(not(test), no_std)]
extern crate alloc;
pub use ::qrtr::{qmi, wire as qrtr};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
pub use hub_ipc::{Event, Server, State, Subsystem};
use qrtr::{Header, NODE_BCAST, PORT_CTRL};
pub mod ipa;
pub mod locator;
pub mod recovery;
pub mod rmtfs;
pub mod schedule;
pub mod slim;
pub mod ssctl;
pub mod tftp;
/// What the router needs from the system.
pub trait Platform {
    /// One whole QRTR packet to `node`: the modem (node 0) or the ADSP, each on its own GLINK IPCRTR.
    fn send(&mut self, node: u32, packet: &[u8]) -> Result<(), i32>;
    /// The same, one attempt and no waiting (the TFTP window's blocks: a refusal keeps the block for the next
    /// `retry`, it never blocks the loop). Platforms without one send.
    fn try_send(&mut self, node: u32, packet: &[u8]) -> Result<(), i32> {
        self.send(node, packet)
    }
    /// The rmtfs carve-out the modem reads its EFS from.
    fn rmtfs_read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), i32>;
    fn rmtfs_write(&mut self, offset: u32, data: &[u8]) -> Result<(), i32>;
    fn log(&mut self, args: fmt::Arguments);
    /// The size of a read-only file on the modem's firmware partition (modem_a, "IMAGE/WLANMDSP.MBN"), for TFTP.
    fn fw_size(&mut self, _path: &str) -> Result<usize, i32> {
        Err(-5) // KErrNotSupported
    }
    /// Its bytes at `offset` into `buf`: how many (fewer at its end).
    fn fw_read(&mut self, _path: &str, _offset: usize, _buf: &mut [u8]) -> Result<usize, i32> {
        Err(-5)
    }
    /// The ADSP powered the audio SLIMbus up: start the kernel's satellite controller (HAL SlimStart, OP12c).
    fn slim_start(&mut self) -> Result<(), i32> {
        Err(-5)
    }
    /// The wall clock, UTC Unix milliseconds, for the call log; 0 = unknown.
    fn utc_ms(&mut self) -> i64 {
        0
    }
}

pub const NODE: u32 = 1;
const MODEM_NODE: u32 = 0;
const RMTFS_PORT: u32 = 0x10;
const LOCATOR_PORT: u32 = 0x11;
const TFTP_PORT: u32 = 0x12;
const IPA_PORT: u32 = 0x13;
/// our SSCTL client port (the "subsystem up" events, ssctl.rs)
const SSCTL_PORT: u32 = 0x25;
/// our client port for the ADSP's SLIMbus service (slim.rs)
const SLIM_PORT: u32 = 0x29;
const FIRST_TRANSFER_PORT: u32 = 0x100;
/// (service, version, instance, our port); the IPA server is announced only once the kernel runs IPA
const SERVICES: [(u32, u32, u32, u32); 4] = [
    (rmtfs::SERVICE, rmtfs::VERSION, rmtfs::INSTANCE, RMTFS_PORT),
    (
        locator::SERVICE,
        locator::VERSION,
        locator::INSTANCE,
        LOCATOR_PORT,
    ),
    (tftp::SERVICE, tftp::VERSION, tftp::INSTANCE, TFTP_PORT),
    (ipa::SERVICE, ipa::VERSION, ipa::INSTANCE, IPA_PORT),
];
const IPA: u32 = ipa::SERVICE;
pub const KERR_NOT_READY: i32 = -18;
pub const KERR_ARGUMENT: i32 = -6;
pub const KERR_IN_USE: i32 = -14;
pub const KERR_NOT_FOUND: i32 = -1;
/// One QMI client: its server, our port, the transaction counter and the requests still unanswered (txn, id).
struct Client {
    dst: (u32, u32),
    port: u32,
    txn: u16,
    pending: Vec<(u16, u16)>,
}

pub struct Router {
    /// Log every QRTR packet both ways (bring-up).
    pub trace: bool,
    rmtfs: Option<rmtfs::Rmtfs>,
    /// Startup policy: false prevents automatic online requests (not a runtime power-off command).
    pub radio_enabled: bool,
    /// Terminal radio failure; late packets cannot recreate clients without a reboot.
    radio_failed: bool,
    pub servers: Vec<Server>,
    pub files: Vec<(String, Vec<u8>)>,
    /// The kernel runs IPA (MODEMD's HAL IpaStart succeeded): then the IPA handshake runs and LTE stays allowed.
    /// Without it, voice-only: 2G/3G circuit-switched (NAS system selection, until power cycle), because on LTE data
    /// the modem asserts in its IPA path ("IPA Assert: new_free_space > 0", C5).
    pub ipa_up: bool,
    ipa: ipa::Handshake,
    /// INIT_DRIVER couldn't go out yet: tick retries it (last tried at ipa_init_at)
    ipa_init_due: bool,
    ipa_init_at: u64,
    transfers: Vec<tftp::Transfer>,
    /// firmware reads in progress (the modem's WLAN domain image)
    readers: Vec<tftp::Reader>,
    next_port: u32,
    /// the nodes whose HELLO we answered (the modem, the ADSP)
    hello_seen: Vec<u32>,
    /// the SSCTL servers (node, port): the modem's, the ADSP's
    ssctl: [Option<(u32, u32)>; 2],
    ssctl_txn: u16,
    /// the ADSP's SLIMbus server (node, port), our last request (txn, id), and whether the bus is up
    slim: Option<(u32, u32)>,
    slim_req: (u16, u16),
    slim_up: bool,
    /// a graceful modem shutdown asked over SSCTL: (transaction, answered, ready indication seen)
    shutdown: Option<(u16, bool, bool)>,
    /// essential packets the transport refused, sent again by `tick` in order
    outbox: Vec<Unsent>,
    outbox_at: u64,
    ipa_client: Option<Client>,
    bindings: Vec<(u32, u32)>,
    events: Vec<Event>,
    generation: u32,
}
/// (type, our port, destination, payload)
type Unsent = (u32, u32, (u32, u32), Vec<u8>);
/// essential packets kept for a retry at most; an older one gives way (logged)
const OUTBOX: usize = 16;
/// how often `tick` retries them (a refused send can take ~200 ms in the kernel)
const OUTBOX_RETRY_MS: u64 = 1000;

impl Router {
    pub fn new(images: [Vec<u8>; 4], rmtfs_phys: u64) -> Self {
        Self::with_rmtfs(Some(rmtfs::Rmtfs::new(images, rmtfs_phys)))
    }

    /// ADSP support before radio partitions and carve-out are available. No RMTFS is advertised or served.
    pub fn support_only() -> Self {
        Self::with_rmtfs(None)
    }

    /// The radio storage is attached (a recovery can boot the modem again without reading the partitions).
    pub fn radio_attached(&self) -> bool {
        self.rmtfs.is_some()
    }

    /// Attach real radio storage without resetting ADSP discovery, transactions or queued replies.
    pub fn attach_radio(&mut self, images: [Vec<u8>; 4], phys: u64) -> Result<(), i32> {
        if self.rmtfs.is_some() {
            return Err(KERR_IN_USE);
        }
        if phys == 0
            || phys % 512 != 0
            || phys.checked_add(0x20_0000).is_none()
            || images.iter().any(Vec::is_empty)
        {
            return Err(KERR_ARGUMENT);
        }
        self.rmtfs = Some(rmtfs::Rmtfs::new(images, phys));
        Ok(())
    }
    fn with_rmtfs(rmtfs: Option<rmtfs::Rmtfs>) -> Self {
        Self {
            trace: false,
            rmtfs,
            radio_enabled: true,
            radio_failed: false,
            servers: Vec::new(),
            files: Vec::new(),
            ipa_up: false,
            ipa: ipa::Handshake::default(),
            ipa_init_due: false,
            ipa_init_at: 0,
            transfers: Vec::new(),
            readers: Vec::new(),
            next_port: FIRST_TRANSFER_PORT,
            hello_seen: Vec::new(),
            ssctl: [None; 2],
            ssctl_txn: 0,
            slim: None,
            slim_req: (0, 0),
            slim_up: false,
            shutdown: None,
            outbox: Vec::new(),
            outbox_at: 0,
            ipa_client: None,
            bindings: Vec::new(),
            events: Vec::new(),
            generation: 0,
        }
    }

    /// One packet out; false if the transport refused it (logged).
    fn send(
        &mut self,
        p: &mut dyn Platform,
        ty: u32,
        src_port: u32,
        dst: (u32, u32),
        payload: &[u8],
    ) -> bool {
        let h = Header {
            ty,
            src_node: NODE,
            src_port,
            confirm_rx: 0,
            size: 0,
            dst_node: dst.0,
            dst_port: dst.1,
        };
        if self.trace {
            trace(p, ">", &h, payload);
        }
        let mut packet = qrtr::encode(&h, payload);
        let sent = p.send(dst.0, &packet);
        hub_ipc::wipe(&mut packet); // it may carry a SIM PIN
        if let Err(e) = sent {
            p.log(format_args!(
                "qrtr: send type {ty} to {}:{} failed ({e})",
                dst.0, dst.1 as i32
            ));
            return false;
        }
        true
    }

    /// A packet that must arrive (flow control, control, SSCTL, the subscriptions): refused, or behind others that
    /// were, it waits in the outbox and `tick` sends it in order. True if it went now. One lost RESUME_TX stalls
    /// the sender's flow for good (2026-11-09 review F07).
    fn send_must(
        &mut self,
        p: &mut dyn Platform,
        ty: u32,
        src_port: u32,
        dst: (u32, u32),
        payload: &[u8],
    ) -> bool {
        if self.outbox.is_empty() && self.send(p, ty, src_port, dst, payload) {
            return true;
        }
        if self.outbox.len() >= OUTBOX {
            let (ty, ..) = self.outbox.remove(0);
            p.log(format_args!("qrtr: outbox full: type {ty} dropped"));
        }
        self.outbox.push((ty, src_port, dst, payload.to_vec()));
        false
    }

    /// The outbox, oldest first, until the transport refuses one.
    fn flush(&mut self, p: &mut dyn Platform) {
        while let Some((ty, port, dst, data)) = self.outbox.first().cloned() {
            if !self.send(p, ty, port, dst, &data) {
                return;
            }
            self.outbox.remove(0);
        }
    }

    fn ctrl(&mut self, p: &mut dyn Platform, ty: u32, dst: (u32, u32), words: [u32; 4]) {
        self.send_must(p, ty, PORT_CTRL, dst, &qrtr::ctrl(ty, words));
    }

    /// Our servers: IPA's only while the kernel runs IPA.
    fn services(&self) -> impl Iterator<Item = (u32, u32, u32, u32)> {
        let ipa_up = self.ipa_up;
        let radio = self.rmtfs.is_some();
        SERVICES
            .into_iter()
            .filter(move |s| (radio || s.0 != rmtfs::SERVICE) && (ipa_up && radio || s.0 != IPA))
    }

    fn announce(&mut self, p: &mut dyn Platform, dst: (u32, u32)) {
        let services: Vec<_> = self.services().collect();
        for (service, version, instance, port) in services {
            self.ctrl(
                p,
                qrtr::TYPE_NEW_SERVER,
                dst,
                [service, qrtr::instance_word(version, instance), NODE, port],
            );
        }
    }

    /// Say HELLO to the modem's router and announce our services.
    pub fn start(&mut self, p: &mut dyn Platform) {
        if self.rmtfs.is_none() || !self.radio_enabled || self.radio_failed {
            return;
        }
        self.events.push(Event::RadioStarted);
        self.ctrl(p, qrtr::TYPE_HELLO, (MODEM_NODE, PORT_CTRL), [0; 4]);
        self.announce(p, (MODEM_NODE, PORT_CTRL));
    }

    /// A processor's SSCTL server appeared. Once both are known, tell each that the other is up, in Linux's order
    /// (sysmon: the running modem hears of the ADSP, then the ADSP gets the replay of the modem). An ADSP restart
    /// re-announces its server and so sends both again.
    fn ssctl_up(&mut self, p: &mut dyn Platform, s: Server) {
        let k = match (s.instance & 0xff, s.instance >> 8) {
            (ssctl::VERSION, ssctl::MODEM) => 0,
            (ssctl::VERSION, ssctl::ADSP) => 1,
            _ => return,
        };
        self.ssctl[k] = Some((s.node, s.port));
        let [Some(modem), Some(adsp)] = self.ssctl else {
            return;
        };
        let mut now = true;
        for (dst, name) in [(modem, "adsp"), (adsp, "modem")] {
            self.ssctl_txn = self.ssctl_txn.wrapping_add(1).max(1);
            let mut b = qmi::Builder::new(qmi::REQUEST, self.ssctl_txn, ssctl::SUBSYS_EVENT_REQ);
            for (t, v) in ssctl::event_tlvs(name, ssctl::Event::AfterPowerup) {
                b = b.tlv(t, &v);
            }
            now &= self.send_must(p, qrtr::TYPE_DATA, SSCTL_PORT, dst, &b.finish());
        }
        p.log(format_args!(
            "ssctl: {} the modem \"adsp up\" and the adsp \"modem up\"",
            if now { "told" } else { "queued for" }
        ));
    }

    /// Ask the running modem to shut down (Linux sysmon before a stop): false without its SSCTL server. Its answer and
    /// SHUTDOWN_READY_IND show in `modem_shutdown`.
    pub fn request_modem_shutdown(&mut self, p: &mut dyn Platform) -> bool {
        let Some(modem) = self.ssctl[0] else {
            return false;
        };
        self.ssctl_txn = self.ssctl_txn.wrapping_add(1).max(1);
        self.shutdown = Some((self.ssctl_txn, false, false));
        let b = qmi::Builder::new(qmi::REQUEST, self.ssctl_txn, ssctl::SHUTDOWN);
        self.send_must(p, qrtr::TYPE_DATA, SSCTL_PORT, modem, &b.finish());
        true
    }

    /// The asked shutdown: (answered, ready); None if none was asked.
    pub fn modem_shutdown(&self) -> Option<(bool, bool)> {
        self.shutdown.map(|(_, answered, ready)| (answered, ready))
    }

    /// Tell the ADSP (if its SSCTL server is up) what the modem does: before/after shutdown, before power-up
    /// (after power-up goes out from `ssctl_up` when the modem's server reappears).
    pub fn notify_adsp(&mut self, p: &mut dyn Platform, event: ssctl::Event) {
        let Some(adsp) = self.ssctl[1] else {
            return;
        };
        self.ssctl_txn = self.ssctl_txn.wrapping_add(1).max(1);
        let mut b = qmi::Builder::new(qmi::REQUEST, self.ssctl_txn, ssctl::SUBSYS_EVENT_REQ);
        for (t, v) in ssctl::event_tlvs("modem", event) {
            b = b.tlv(t, &v);
        }
        // not queued: a refused notice is dropped (Linux sysmon doesn't retry), never ahead of the modem's packets
        let sent = self.send(p, qrtr::TYPE_DATA, SSCTL_PORT, adsp, &b.finish());
        p.log(format_args!(
            "ssctl: told the adsp \"modem\" {event:?} -> {sent}"
        ));
    }

    /// INIT_DRIVER to the modem's IPA server: true once sent.
    fn init_driver(&mut self, p: &mut dyn Platform) -> bool {
        // the uC reported in on an earlier boot of this modem (DRIVER_INIT_COMPLETE): IPA kept running, skip its load
        let tlvs = ipa::init_driver_tlvs(self.ipa.uc_ready);
        let refs: Vec<(u8, &[u8])> = tlvs.iter().map(|(t, v)| (*t, v.as_slice())).collect();
        let sent = self.ipa_request(p, ipa::INIT_DRIVER, &refs);
        p.log(format_args!(
            "ipa: INIT_DRIVER {} (skip_uc_load {})",
            if sent { "sent" } else { "not sent yet" },
            u8::from(self.ipa.uc_ready)
        ));
        sent
    }

    /// IPA's INIT_COMPLETE indication, from our server to the modem's IPA server, once the handshake is in.
    fn ipa_complete(&mut self, p: &mut dyn Platform) {
        if !self.ipa.complete_due() {
            return;
        }
        let Some(dst) = self.ipa_client.as_ref().map(|c| c.dst) else {
            return;
        };
        let ind = qmi::Builder::new(qmi::INDICATION, 1, ipa::INIT_COMPLETE)
            .result(0)
            .finish();
        self.send_must(p, qrtr::TYPE_DATA, IPA_PORT, dst, &ind);
        p.log(format_args!("ipa: handshake complete"));
        self.events.push(Event::State(self.state())); // (C10) MODEMD may start data now
    }

    /// One QRTR packet from the modem.
    pub fn handle(&mut self, p: &mut dyn Platform, packet: &[u8]) {
        let Some((h, payload)) = qrtr::decode(packet) else {
            p.log(format_args!(
                "qrtr: not a v1 packet ({} bytes)",
                packet.len()
            ));
            return;
        };
        if self.trace {
            trace(p, "<", &h, payload);
        }
        if h.dst_node != NODE && h.dst_node != NODE_BCAST {
            return;
        }
        if h.src_node == MODEM_NODE
            && (self.radio_failed || !self.radio_enabled || self.rmtfs.is_none())
        {
            return; // no SSR yet: late packets must not resurrect a terminally failed radio
        }
        let from = (h.src_node, h.src_port);
        // flow control: a sender marks a packet confirm_rx and waits for RESUME_TX before it sends that port more.
        // Every type, control included: unconfirmed NEW_SERVERs stalled the modem's announcements, and DMS or UIM
        // never arrived (C5, 2026-11-09). Linux confirms whatever a socket receives.
        if h.confirm_rx != 0 && h.ty != qrtr::TYPE_RESUME_TX {
            self.send_must(
                p,
                qrtr::TYPE_RESUME_TX,
                h.dst_port,
                from,
                &qrtr::ctrl(qrtr::TYPE_RESUME_TX, [NODE, h.dst_port, 0, 0]),
            );
        }
        match h.ty {
            qrtr::TYPE_DATA => self.data(p, &h, payload),
            qrtr::TYPE_HELLO if !self.hello_seen.contains(&h.src_node) => {
                self.hello_seen.push(h.src_node);
                self.ctrl(p, qrtr::TYPE_HELLO, (h.src_node, PORT_CTRL), [0; 4]);
                self.announce(p, (h.src_node, PORT_CTRL));
            }
            qrtr::TYPE_NEW_SERVER | qrtr::TYPE_DEL_SERVER => {
                let Some((_, [service, instance, node, port])) = qrtr::ctrl_words(payload) else {
                    return;
                };
                let s = Server {
                    service,
                    instance,
                    node,
                    port,
                };
                self.servers.retain(|x| *x != s);
                if h.ty == qrtr::TYPE_DEL_SERVER || (service == 0 && port == 0) {
                    self.events.push(Event::ServerDown(s));
                    return;
                }
                self.servers.push(s);
                if service == ssctl::SERVICE {
                    self.ssctl_up(p, s);
                }
                if service == slim::SERVICE && node != MODEM_NODE {
                    self.slim = Some((node, port));
                    self.slim_up = false;
                    self.slim_request(p, slim::SELECT_INSTANCE);
                }
                p.log(format_args!(
                    "qrtr: server {service} v{} i{} at {node}:{port}",
                    instance & 0xff,
                    instance >> 8
                ));
                if service == IPA {
                    self.ipa_client_up(p, s);
                } else if self.bindings.iter().any(|b| b.0 == service) {
                    self.events.push(Event::ServerUp(s));
                }
            }
            qrtr::TYPE_NEW_LOOKUP => {
                // the remote looks up our services: matching NEW_SERVERs, then an empty one ends the list
                let Some((_, [service, instance, _, _])) = qrtr::ctrl_words(payload) else {
                    return;
                };
                // what the remote expects to find here (Wi-Fi W0: services the modem waits for)
                p.log(format_args!(
                    "qrtr: lookup {service} i{} from {}:{}",
                    instance >> 8,
                    h.src_node,
                    h.src_port
                ));
                let services: Vec<_> = self.services().collect();
                for (s, v, i, port) in services {
                    if (service == 0 || service == s)
                        && (instance == 0 || instance == qrtr::instance_word(v, i))
                    {
                        self.ctrl(
                            p,
                            qrtr::TYPE_NEW_SERVER,
                            from,
                            [s, qrtr::instance_word(v, i), NODE, port],
                        );
                    }
                }
                self.ctrl(p, qrtr::TYPE_NEW_SERVER, from, [0; 4]);
            }
            _ => {} // BYE, DEL_CLIENT, RESUME_TX: nothing to undo yet
        }
    }

    fn data(&mut self, p: &mut dyn Platform, h: &Header, payload: &[u8]) {
        let from = (h.src_node, h.src_port);
        match h.dst_port {
            IPA_PORT if self.ipa_up => {
                let Some(m) = qmi::Msg::parse(payload) else {
                    return;
                };
                if m.ty != qmi::REQUEST {
                    return;
                }
                let resp = self.ipa.request(&m);
                p.log(format_args!(
                    "ipa: request {:#x} from the modem{}",
                    m.id,
                    if resp.is_some() {
                        ""
                    } else {
                        " (no handler: unanswered, as Linux)"
                    }
                ));
                if let Some(resp) = resp {
                    self.send_must(p, qrtr::TYPE_DATA, IPA_PORT, from, &resp);
                }
                self.ipa_complete(p);
            }
            RMTFS_PORT | LOCATOR_PORT => {
                let Some(m) = qmi::Msg::parse(payload) else {
                    return;
                };
                let resp = if h.dst_port == RMTFS_PORT {
                    let Some(rmtfs) = &mut self.rmtfs else {
                        return;
                    };
                    rmtfs.handle(p, &m)
                } else {
                    locator::handle(&m)
                };
                if h.dst_port == LOCATOR_PORT {
                    let name = m.tlv(1).unwrap_or(&[]);
                    p.log(format_args!(
                        "locator: {:?}",
                        core::str::from_utf8(name).unwrap_or("?")
                    ));
                }
                self.send_must(p, qrtr::TYPE_DATA, h.dst_port, from, &resp);
            }
            SSCTL_PORT => {
                let Some(m) = qmi::Msg::parse(payload) else {
                    return;
                };
                if m.id == ssctl::SHUTDOWN && h.src_node == MODEM_NODE {
                    if let Some(s) = &mut self.shutdown {
                        if m.ty == qmi::RESPONSE && m.txn == s.0 {
                            s.1 = true;
                            p.log(format_args!(
                                "ssctl: the modem took the shutdown request -> {:?}",
                                m.result().unwrap_or(Err(u16::MAX))
                            ));
                        } else if m.ty == qmi::INDICATION {
                            s.2 = true;
                            p.log(format_args!("ssctl: the modem is ready to shut down"));
                        }
                    }
                    return;
                }
                if m.ty != qmi::RESPONSE {
                    return; // the answers only (the processors send other messages on this port too)
                }
                let who = if h.src_node == MODEM_NODE {
                    "modem"
                } else {
                    "adsp"
                };
                p.log(format_args!(
                    "ssctl: the {who} took event {} -> {:?}",
                    m.txn,
                    m.result().unwrap_or(Err(u16::MAX))
                ));
            }
            TFTP_PORT => match tftp::request(payload, from, self.next_port) {
                tftp::Action::Reply(r) => {
                    p.log(format_args!("tftp: refused {:?}", tftp_name(payload)));
                    self.send_must(p, qrtr::TYPE_DATA, TFTP_PORT, from, &r);
                }
                tftp::Action::Start(t, first) => {
                    p.log(format_args!("tftp: write {:?}", t.name));
                    self.next_port += 1;
                    let port = t.port;
                    self.transfers.push(t);
                    self.send_must(p, qrtr::TYPE_DATA, port, from, &first);
                }
                tftp::Action::Read(q) => match self.read_size(p, &q.path) {
                    Ok((size, ram)) => {
                        p.log(format_args!(
                            "tftp: read {:?} ({size} bytes), blksize {} wsize {} rsize {} seek {:?}",
                            tftp_name(payload),
                            q.blksize,
                            q.wsize,
                            q.rsize,
                            q.seek
                        ));
                        let port = self.next_port;
                        self.next_port += 1;
                        let (mut r, first) =
                            tftp::start_read(q, from, port, size, &mut |f, at, b| match ram
                                .as_deref()
                            {
                                Some(data) => Ok(tftp::read_bytes(data, at, b)),
                                None => p.fw_read(f, at, b),
                            });
                        r.ram = ram;
                        if self.readers.len() >= 8 {
                            self.readers.remove(0); // abandoned reads: keep the newest
                        }
                        self.readers.push(r);
                        self.send_must(p, qrtr::TYPE_DATA, port, from, &first);
                    }
                    Err(e) => {
                        p.log(format_args!("tftp: refused {:?} ({e})", tftp_name(payload)));
                        let r = tftp::error(1, "File not found");
                        self.send_must(p, qrtr::TYPE_DATA, TFTP_PORT, from, &r);
                    }
                },
                tftp::Action::Ignore => {}
            },
            port if self
                .readers
                .iter()
                .any(|r| r.port == port && r.peer == from) =>
            {
                let i = self
                    .readers
                    .iter()
                    .position(|r| r.port == port)
                    .unwrap_or(0);
                let ram = self.readers[i].ram.take();
                let (mut out, done) =
                    tftp::reader(
                        &self.readers[i],
                        payload,
                        &mut |f, at, b| match ram.as_deref() {
                            Some(data) => Ok(tftp::read_bytes(data, at, b)),
                            None => p.fw_read(f, at, b),
                        },
                    );
                self.readers[i].ram = ram;
                if done {
                    // the last word is an ERROR when the read failed: it must arrive; DATA left unsent is dropped
                    let r = self.readers.remove(i);
                    if let Some(e) = out.pop().filter(|d| d.starts_with(&[0, 5])) {
                        self.send_must(p, qrtr::TYPE_DATA, port, from, &e);
                    }
                    p.log(format_args!("tftp: read of {} done", r.path));
                } else {
                    // the window this ACK asked for replaces one still going out (the modem re-ACKs the block it
                    // has after a timeout: what it still wants starts there); the pump sends it as intents come
                    out.reverse();
                    self.readers[i].window = out;
                    self.pump(p);
                }
            }
            0x24 if self.ipa_client.as_ref().is_some_and(|c| c.dst == from) => {
                self.ipa_response(p, payload);
            }
            SLIM_PORT if self.slim == Some(from) => self.slim_response(p, payload),
            port if self.bindings.iter().any(|b| b.1 == port) => {
                self.events.push(Event::Packet {
                    src: from,
                    dst_port: port,
                    payload: payload.to_vec(),
                });
            }
            port => {
                let Some(i) = self.transfers.iter().position(|t| t.port == port) else {
                    p.log(format_args!(
                        "qrtr: {} bytes for unserved port {port} from {}:{}, dropped",
                        payload.len(),
                        from.0,
                        from.1
                    ));
                    return;
                };
                let (reply, done) = tftp::transfer(&mut self.transfers[i], payload);
                if let Some(r) = reply {
                    self.send_must(p, qrtr::TYPE_DATA, port, from, &r);
                }
                if done {
                    let t = self.transfers.remove(i);
                    p.log(format_args!(
                        "tftp: {:?} {} bytes kept in RAM",
                        t.name,
                        t.data.len()
                    ));
                    self.files.retain(|f| f.0 != t.name);
                    self.files.push((t.name, t.data));
                }
            }
        }
    }

    /// Rebuild volatile state after a confirmed kernel stop. RAM EFS and user intent survive.
    /// `keep_adsp`: the ADSP kept running, so its servers, queued replies, HELLO and TFTP traffic stay. The radio
    /// storage (RAM EFS), the startup policy, the trace switch and the port counter always do; the Wi-Fi firmware's
    /// client goes with the modem (it lives on the modem node) and starts again when its service reappears.
    pub fn reset(&mut self, keep_adsp: bool) {
        let rmtfs = self
            .rmtfs
            .take()
            .map(|mut r| rmtfs::Rmtfs::new(core::mem::take(&mut r.images), r.phys));
        // Linux keeps these across a modem restart: the uC stays loaded (IPA kept running), and a restarted modem
        // need not register for indications again
        let (uc_ready, indications) = (self.ipa.uc_ready, self.ipa.indications);
        let ipa_up = self.ipa_up;
        let not_modem = |node: u32| keep_adsp && node != MODEM_NODE;
        let retained: Vec<Server> = self
            .servers
            .iter()
            .copied()
            .filter(|s| not_modem(s.node))
            .collect();
        let mut outbox = core::mem::take(&mut self.outbox);
        outbox.retain(|(_, _, dst, _)| not_modem(dst.0));
        let mut hello = core::mem::take(&mut self.hello_seen);
        hello.retain(|&n| not_modem(n));
        let mut transfers = core::mem::take(&mut self.transfers);
        transfers.retain(|t| not_modem(t.peer.0));
        let mut readers = core::mem::take(&mut self.readers);
        readers.retain(|r| not_modem(r.peer.0));
        let (trace, radio_enabled, next_port) = (self.trace, self.radio_enabled, self.next_port);
        let bindings = core::mem::take(&mut self.bindings);
        let generation = self.generation.wrapping_add(1);
        *self = Self::with_rmtfs(rmtfs);
        self.bindings = bindings;
        self.generation = generation;
        self.events.push(Event::Reset {
            subsystem: if keep_adsp {
                Subsystem::Mss
            } else {
                Subsystem::All
            },
            generation,
        });
        self.trace = trace;
        self.radio_enabled = radio_enabled;
        self.next_port = next_port;
        self.outbox = outbox;
        self.hello_seen = hello;
        self.transfers = transfers;
        self.readers = readers;
        self.ipa.uc_ready = uc_ready;
        self.ipa.indications = indications;
        self.ipa_up = ipa_up;
        self.servers = retained;
        for s in &self.servers {
            if s.service == ssctl::SERVICE
                && s.instance == qrtr::instance_word(ssctl::VERSION, ssctl::ADSP)
            {
                self.ssctl[1] = Some((s.node, s.port));
            }
        }
        self.events.push(Event::State(self.state()));
    }
    pub fn lost(&mut self) {
        self.reset(true);
        self.radio_failed = true;
        self.events.push(Event::State(self.state()));
    }
    /// Remove a closed IPC session's port and any of its unsent requests.
    pub fn unbind(&mut self, port: u32) {
        self.bindings.retain(|b| b.1 != port);
        self.outbox.retain(|(_, p, _, _)| *p != port);
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }

    /// The pre-stop Reset was acknowledged already; reopen without announcing a second generation.
    pub fn restart_quiesced(&mut self) {
        let generation = self.generation;
        self.reset(true);
        self.generation = generation;
        self.events.retain(|e| !matches!(e, Event::Reset { .. }));
    }

    pub fn state(&self) -> State {
        State {
            radio_attached: self.radio_attached(),
            radio_enabled: self.radio_enabled,
            radio_failed: self.radio_failed,
            ipa_up: self.ipa_up,
            ipa_ready: self.ipa_up && self.ipa.complete_sent,
        }
    }
    pub fn next_event(&mut self) -> Option<Event> {
        if self.events.is_empty() {
            None
        } else {
            Some(self.events.remove(0))
        }
    }
    pub fn bus<'a>(&'a mut self, platform: &'a mut dyn Platform) -> Connection<'a> {
        Connection {
            router: self,
            platform,
        }
    }
    /// The size of a file the modem reads: one it wrote earlier (`/readwrite/`, kept in RAM: it writes
    /// `mcfg.tmp` and reads it back, and Linux tqftpserv answers that) or a firmware file.
    fn read_size(
        &mut self,
        p: &mut dyn Platform,
        path: &str,
    ) -> Result<(usize, Option<Vec<u8>>), i32> {
        if path.starts_with(tftp::RW_PREFIX) {
            let f = self
                .files
                .iter()
                .find(|f| f.0 == path)
                .ok_or(KERR_NOT_FOUND)?;
            return Ok((f.1.len(), Some(f.1.clone())));
        }
        p.fw_size(path).map(|n| (n, None))
    }

    /// The TFTP windows' blocks, in order, until the transport refuses one (no modem intent for 7.7 KB yet: the
    /// kernel asked for one); the rest waits for the next call. Never blocks.
    fn pump(&mut self, p: &mut dyn Platform) {
        for r in &mut self.readers {
            while let Some(d) = r.window.last() {
                let h = Header {
                    ty: qrtr::TYPE_DATA,
                    src_node: NODE,
                    src_port: r.port,
                    confirm_rx: 0,
                    size: 0,
                    dst_node: r.peer.0,
                    dst_port: r.peer.1,
                };
                if p.try_send(r.peer.0, &qrtr::encode(&h, d)).is_err() {
                    break;
                }
                r.window.pop();
            }
        }
    }

    /// Run between cellular intent and command timers to preserve the shared retry order.
    pub fn retry(&mut self, p: &mut dyn Platform, now: u64) {
        self.pump(p);
        if !self.outbox.is_empty() && now.saturating_sub(self.outbox_at) >= OUTBOX_RETRY_MS {
            self.outbox_at = now;
            self.flush(p);
        }
    }
    /// Run after cellular SMS timers, before NAS polls (C5/C6 ordering).
    pub fn tick(&mut self, p: &mut dyn Platform, now: u64) {
        if self.ipa_init_due && now.saturating_sub(self.ipa_init_at) >= 2000 {
            self.ipa_init_at = now;
            self.ipa_init_due = !self.init_driver(p);
        }
    }
    /// One request to the ADSP's SLIMbus service: SELECT_INSTANCE, then POWER (slim.rs).
    fn slim_request(&mut self, p: &mut dyn Platform, id: u16) {
        let Some(dst) = self.slim else {
            return;
        };
        let txn = self.slim_req.0.wrapping_add(1).max(1);
        self.slim_req = (txn, id);
        let mut b = qmi::Builder::new(qmi::REQUEST, txn, id);
        if id == slim::SELECT_INSTANCE {
            for (t, v) in slim::select_tlvs() {
                b = b.tlv(t, &v);
            }
        } else {
            for (t, v) in slim::power_tlvs() {
                b = b.tlv(t, &v);
            }
        }
        self.send_must(p, qrtr::TYPE_DATA, SLIM_PORT, dst, &b.finish());
    }

    fn slim_response(&mut self, p: &mut dyn Platform, payload: &[u8]) {
        let Some(m) = qmi::Msg::parse(payload).filter(|m| m.ty == qmi::RESPONSE) else {
            return;
        };
        if (m.txn, m.id) != self.slim_req {
            return;
        }
        let r = m.result().unwrap_or(Err(u16::MAX));
        p.log(format_args!("slim: the adsp took {:#x} -> {r:?}", m.id));
        if r.is_err() {
            return;
        }
        if m.id == slim::SELECT_INSTANCE {
            self.slim_request(p, slim::POWER);
        } else if m.id == slim::POWER && !self.slim_up {
            self.slim_up = true;
            let r = p.slim_start();
            p.log(format_args!("slim: bus powered; kernel SlimStart -> {r:?}"));
        }
    }

    fn ipa_client_up(&mut self, p: &mut dyn Platform, s: Server) {
        if s.node == MODEM_NODE
            && (self.rmtfs.is_none() || !self.radio_enabled || self.radio_failed)
        {
            return;
        }
        match &mut self.ipa_client {
            Some(c) => c.dst = (s.node, s.port),
            None => {
                self.ipa_client = Some(Client {
                    dst: (s.node, s.port),
                    port: 0x24,
                    txn: 0,
                    pending: Vec::new(),
                })
            }
        }
        if self.ipa_up {
            self.ipa_init_due = !self.init_driver(p);
        }
    }
    fn ipa_request(&mut self, p: &mut dyn Platform, id: u16, tlvs: &[(u8, &[u8])]) -> bool {
        let Some(c) = &mut self.ipa_client else {
            return false;
        };
        c.txn = c.txn.wrapping_add(1).max(1);
        let mut b = qmi::Builder::new(qmi::REQUEST, c.txn, id);
        for (t, v) in tlvs {
            b = b.tlv(*t, v);
        }
        if c.pending.len() >= 16 {
            c.pending.remove(0);
        }
        c.pending.push((c.txn, id));
        let (port, dst) = (c.port, c.dst);
        self.send(p, qrtr::TYPE_DATA, port, dst, &b.finish())
    }
    fn ipa_response(&mut self, p: &mut dyn Platform, payload: &[u8]) {
        let Some(m) = qmi::Msg::parse(payload).filter(|m| m.ty == qmi::RESPONSE) else {
            return;
        };
        let Some(c) = &mut self.ipa_client else {
            return;
        };
        let Some(k) = c.pending.iter().position(|&r| r == (m.txn, m.id)) else {
            p.log(format_args!(
                "qmi: service {} response {:#x} txn {} not ours",
                IPA, m.id, m.txn
            ));
            return;
        };
        c.pending.remove(k);
        self.events.push(Event::RadioResponse);
        if m.result() != Some(Ok(())) {
            p.log(format_args!(
                "qmi: service {} request {:#x} failed {:?}",
                IPA,
                m.id,
                m.result()
            ));
        } else if m.id == ipa::INIT_DRIVER {
            p.log(format_args!("ipa: the modem took INIT_DRIVER"));
            self.ipa.modem_ready = true;
            self.ipa_complete(p);
        }
    }
}

pub struct Connection<'a> {
    router: &'a mut Router,
    platform: &'a mut dyn Platform,
}
impl hub_ipc::Bus for Connection<'_> {
    fn bind(&mut self, service: u32, port: u32) -> Result<(), i32> {
        if let Some(b) = self.router.bindings.iter().find(|b| b.1 == port) {
            return if b.0 == service {
                Ok(())
            } else {
                Err(KERR_IN_USE)
            };
        }
        // 0x24 IPA, 0x25 SSCTL and 0x29 SLIMbus are the hub's own clients; 0x26 is WIFID's WLFW client (S5), 0x28
        // GNSSD's LOC (GN1), 0x2a-0x2d MODEMD's WDS (v4, v6), WDA and DPM (C10); up to 0x2f for later clients
        if !(0x20..=0x2f).contains(&port) || matches!(port, 0x24 | 0x25 | SLIM_PORT) {
            return Err(KERR_ARGUMENT);
        }
        self.router.bindings.push((service, port));
        Ok(())
    }
    fn send(&mut self, port: u32, dst: (u32, u32), payload: &[u8], essential: bool) -> bool {
        if !self.router.bindings.iter().any(|b| b.1 == port) {
            return false;
        }
        if essential {
            self.router
                .send_must(self.platform, qrtr::TYPE_DATA, port, dst, payload)
        } else {
            self.router
                .send(self.platform, qrtr::TYPE_DATA, port, dst, payload)
        }
    }
    fn log(&mut self, args: fmt::Arguments) {
        self.platform.log(args);
    }
    fn utc_ms(&mut self) -> i64 {
        self.platform.utc_ms()
    }
}
struct Hex<'a>(&'a [u8]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0.iter().take(40) {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// One line per packet: direction, type, src -> dst, size, and the QMI header or control words.
fn trace(p: &mut dyn Platform, dir: &str, h: &Header, payload: &[u8]) {
    let (src, dst) = (h.src_port as i32, h.dst_port as i32);
    if h.ty != qrtr::TYPE_DATA {
        let w = qrtr::ctrl_words(payload).map(|c| c.1).unwrap_or_default();
        p.log(format_args!(
            "{dir} ctrl {} {}:{src} -> {}:{dst} {w:?}",
            h.ty, h.src_node, h.dst_node
        ));
        return;
    }
    let confirm = if h.confirm_rx != 0 { " confirm" } else { "" };
    match qmi::Msg::parse(payload) {
        // a PIN-bearing UIM request, or an APN password (C10): its header only, never its bytes
        Some(m)
            if (m.ty == qmi::REQUEST && hub_ipc::secret_request(m.id))
                || (m.ty == qmi::RESPONSE && hub_ipc::secret_response(m.id)) =>
        {
            p.log(format_args!(
            "{dir} data {}:{src} -> {}:{dst} {} B qmi type {} id {:#x} txn {}{confirm} (redacted)",
            h.src_node,
            h.dst_node,
            payload.len(),
            m.ty,
            m.id,
            m.txn
        ))
        }
        Some(m) => p.log(format_args!(
            "{dir} data {}:{src} -> {}:{dst} {} B qmi type {} id {:#x} txn {}{confirm} {}",
            h.src_node,
            h.dst_node,
            payload.len(),
            m.ty,
            m.id,
            m.txn,
            Hex(payload)
        )),
        None => p.log(format_args!(
            "{dir} data {}:{src} -> {}:{dst} {} B{confirm} {}",
            h.src_node,
            h.dst_node,
            payload.len(),
            Hex(payload)
        )),
    }
}

fn tftp_name(b: &[u8]) -> &str {
    b.get(2..)
        .and_then(|s| s.split(|&c| c == 0).next())
        .and_then(|s| core::str::from_utf8(s).ok())
        .unwrap_or("?")
}

#[cfg(test)]
extern crate self as hub;
#[cfg(test)]
mod tests;
