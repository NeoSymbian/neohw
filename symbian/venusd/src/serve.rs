// SPDX-License-Identifier: Apache-2.0
//! VN6: NeoVideo (crates/neovideo), the hardware decoder for the browser and Files. One decode session at a time on
//! Venus; a client that gets KErrInUse or KErrNotSupported decodes in software.
//!
//! The loop wakes for a client's message or Venus's interrupt (HAL op 9; every [`TICK_US`] as well while a session
//! runs, for the timeouts), reads Venus's messages and completes the waiting requests.

use crate::port::{SYNC_FOR_CPU, Venus};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::pin;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use core::task::{Context, Poll};
use e32::rt::{self, Either};
use e32::server::{self, Message, Server, Service};
use e32::sys::TRequestStatus;
use e32::sys::TVersion;
use e32::{dprintln, time};
use hfi::vdec::{Codec, Decoder, Out, State, avcc_config, avcc_to_annexb};
use neovideo::{END, Picture, Shared, codec, op, shared};

const TICK_US: i32 = 50_000;
/// A session that isn't running this long after OPEN: KErrNotSupported (the client decodes in software).
const OPEN_MS: u64 = 3000;
/// A closing session Venus doesn't finish in this long has its buffers freed anyway.
const CLOSE_MS: u64 = 2000;
/// A session without a request this long (a paused player, a page left in the history) gives Venus to a new OPEN; its
/// client gets KErrArgument next and decodes in software from there.
const IDLE_MS: u64 = 2000;

const KERR_NOT_SUPPORTED: i32 = -5;
const KERR_CANCEL: i32 = -3;
const KERR_ARGUMENT: i32 = -6;
const KERR_OVERFLOW: i32 = -9;
const KERR_IN_USE: i32 = -14;
const KERR_CORRUPT: i32 = -20;
const KERR_TOO_BIG: i32 = -40;

struct Stream {
    owner: u32,
    dec: Decoder,
    /// H.264: the NAL length size and the parameter sets (Annex B), sent before the first packet and after a flush
    nal_len: usize,
    config: Vec<u8>,
    need_config: bool,
    opened_at: u64,
    /// the owner's last request
    active_at: u64,
    open: Option<Message>,
    /// a DECODE or DRAIN waiting for an input buffer
    input: Option<Message>,
    picture: Option<Message>,
    flush: Option<Message>,
    ready: VecDeque<(usize, i64)>,
    ended: bool,
    pictures: u32,
    /// SHARED pictures the client holds (slot bits), until RELEASE
    lent: u64,
    shared: u32,
    /// this thread's CPU time at OPEN (µs), for the close's line
    cpu_at_open: i64,
    /// the failure was logged
    reported: bool,
}

struct Video {
    venus: Venus,
    next_session: u32,
    stream: Option<Stream>,
    /// a stream being closed: Venus must finish before the next OPEN (or [`CLOSE_MS`] pass)
    closing: Option<(Decoder, u64)>,
    /// an OPEN waiting for that
    next: Option<(u32, Message)>,
}

impl Video {
    fn open(&mut self, owner: u32, msg: Message) {
        if let Some(s) = &self.stream
            && s.open.is_none()
            && time::millis().saturating_sub(s.active_at) >= IDLE_MS
        {
            dprintln!(
                "[venusd] session {} idle: Venus goes to session {}",
                s.owner,
                owner
            );
            self.close(s.owner);
        }
        if self.stream.is_some() || self.next.is_some() {
            return msg.complete(KERR_IN_USE);
        }
        if self.closing.is_some() {
            self.next = Some((owner, msg)); // a player switching tracks: the old session ends first
            return;
        }
        let c = match msg.int(0) {
            codec::H264 => Codec::H264,
            codec::VP9 => Codec::Vp9,
            _ => return msg.complete(KERR_NOT_SUPPORTED),
        };
        let (w, h) = (msg.int(1) as u32 & 0xffff, msg.int(1) as u32 >> 16);
        let (mut nal_len, mut config) = (0, Vec::new());
        if c == Codec::H264 {
            let Some(cfg) = msg.read8_vec(2).ok().and_then(|b| avcc_config(&b)) else {
                return msg.complete(KERR_ARGUMENT);
            };
            (nal_len, config) = cfg;
        }
        self.next_session += 1;
        let mut dec = Decoder::new(0x5e55_0100 + self.next_session, c, w, h);
        crate::port::perf(1);
        if let Err(e) = dec.open(&mut self.venus) {
            crate::port::perf(0);
            return msg.complete(e);
        }
        dprintln!("[venusd] open {:?} {}x{} for session {}", c, w, h, owner);
        self.stream = Some(Stream {
            owner,
            dec,
            nal_len,
            config,
            need_config: true,
            opened_at: time::millis(),
            active_at: time::millis(),
            open: Some(msg),
            input: None,
            picture: None,
            flush: None,
            ready: VecDeque::new(),
            ended: false,
            pictures: 0,
            lent: 0,
            shared: 0,
            cpu_at_open: crate::cpu_us(),
            reported: false,
        });
    }

    /// Venus's messages, then every waiting request that can complete now.
    fn step(&mut self) {
        let (stream, closing) = (&mut self.stream, &mut self.closing);
        self.venus.pump(|v, m| {
            if let Some(s) = stream.as_mut() {
                match s.dec.on_msg(v, m) {
                    Some(Out::Frame { slot, pts_us, .. }) => s.ready.push_back((slot, pts_us)),
                    Some(Out::End) => s.ended = true,
                    Some(Out::Configured) => {
                        let (l, crop) = s.dec.layout();
                        dprintln!(
                            "[venusd] configured: stride {} rows {} crop {:?}, {} KB of buffers",
                            l.stride,
                            l.y_rows,
                            crop,
                            s.dec.memory() >> 10
                        );
                    }
                    None => {}
                }
            }
            if let Some((d, _)) = closing.as_mut() {
                d.on_msg(v, m);
            }
        });
        if let Some((d, since)) = self.closing.as_mut() {
            if time::millis() - *since > CLOSE_MS {
                dprintln!(
                    "[venusd] close: no answer in {} ms, freeing its buffers",
                    CLOSE_MS
                );
                d.free(&mut self.venus);
            }
            if d.state() == State::Closed {
                self.closing = None;
                dprintln!("[venusd] session closed");
                if let Some((owner, m)) = self.next.take() {
                    self.open(owner, m);
                }
            }
        }
        let Some(s) = self.stream.as_mut() else {
            return;
        };
        let v = &mut self.venus;
        match s.dec.state() {
            State::Failed(e) => {
                if !s.reported {
                    s.reported = true;
                    dprintln!("[venusd] session failed ({:#x})", e);
                }
                let r = if s.dec.started() {
                    KERR_CORRUPT
                } else {
                    KERR_NOT_SUPPORTED
                };
                for m in [
                    s.open.take(),
                    s.input.take(),
                    s.picture.take(),
                    s.flush.take(),
                ]
                .into_iter()
                .flatten()
                {
                    m.complete(r);
                }
                return;
            }
            State::Running if s.dec.started() => {
                if let Some(m) = s.open.take() {
                    m.complete(0);
                }
                if let Some(m) = s.flush.take() {
                    m.complete(0);
                }
            }
            _ => {}
        }
        if s.open.is_some() && time::millis() - s.opened_at > OPEN_MS {
            dprintln!("[venusd] open: no answer in {} ms", OPEN_MS);
            s.open.take().unwrap().complete(KERR_NOT_SUPPORTED);
        }
        if let Some(m) = s.input.take() {
            match s.dec.input() {
                Some((i, b)) => {
                    let r = if m.function() == op::DRAIN {
                        s.dec.drain(v)
                    } else {
                        fill(s, &m, b.base as *mut u8, b.size as usize).and_then(|n| {
                            s.dec
                                .queue(v, i, n, neovideo::join_pts(m.int(1), m.int(2)), 0)
                        })
                    };
                    m.complete(r.err().unwrap_or(0));
                }
                None => s.input = Some(m),
            }
        }
        if let Some(m) = s.picture.take() {
            if m.function() == op::SHARED
                && let Some((slot, pts)) = s.ready.pop_front()
            {
                match lend(v, &s.dec, &m, slot, pts) {
                    Ok(h) => {
                        s.lent |= 1 << slot;
                        (s.pictures, s.shared) = (s.pictures + 1, s.shared + 1);
                        m.complete_with_handle(h);
                    }
                    Err(e) => {
                        let _ = s.dec.release(v, slot);
                        m.complete(e);
                    }
                }
            } else if let Some((slot, pts)) = s.ready.pop_front() {
                let r = write_picture(v, &s.dec, &m, slot, pts);
                if r != KERR_OVERFLOW {
                    let _ = s.dec.release(v, slot);
                    s.pictures += 1;
                } else {
                    s.ready.push_front((slot, pts)); // the client grows its planes and asks again
                }
                m.complete(r);
            } else if s.ended {
                m.complete(END);
            } else if m.int(3) & shared::WAIT == 0 {
                m.complete(0);
            } else {
                s.picture = Some(m);
            }
        }
    }

    fn close(&mut self, owner: u32) {
        if let Some((o, m)) = self.next.take() {
            if o == owner {
                m.complete(KERR_CANCEL);
            } else {
                self.next = Some((o, m));
            }
        }
        if self.stream.as_ref().is_none_or(|s| s.owner != owner) {
            return;
        }
        let mut s = self.stream.take().unwrap();
        for m in [
            s.open.take(),
            s.input.take(),
            s.picture.take(),
            s.flush.take(),
        ]
        .into_iter()
        .flatten()
        {
            m.complete(KERR_CANCEL);
        }
        for (slot, _) in s.ready.drain(..) {
            let _ = s.dec.release(&mut self.venus, slot);
        }
        let ms = time::millis() - s.opened_at;
        let cpu = (crate::cpu_us() - s.cpu_at_open) / 1000;
        dprintln!(
            "[venusd] close: {} pictures ({} shared, {} held) in {} ms; VENUSD cpu {} ms ({}.{} %)",
            s.pictures,
            s.shared,
            s.lent.count_ones(),
            ms,
            cpu,
            cpu * 100 / ms.max(1) as i64,
            cpu * 1000 / ms.max(1) as i64 % 10
        );
        if let Some((mut d, _)) = self.closing.take() {
            d.free(&mut self.venus); // can't happen: OPEN waits for the last close
        }
        let _ = s.dec.close(&mut self.venus);
        crate::port::perf(0); // the only session: Venus finishes closing at 19.2 MHz
        if s.dec.state() != State::Closed {
            self.closing = Some((s.dec, time::millis()));
        }
    }
}

/// Copy DECODE's packet into input buffer `dst` (`cap` bytes), as Annex B for H.264: its length.
fn fill(s: &mut Stream, m: &Message, dst: *mut u8, cap: usize) -> Result<u32, i32> {
    let n = m.des_len(0)?;
    let pre = if s.need_config { s.config.len() } else { 0 };
    if pre + n > cap {
        return Err(KERR_TOO_BIG);
    }
    // SAFETY: the input buffer is mapped for `cap` bytes, and nothing else uses it while it is idle
    let buf = unsafe { core::slice::from_raw_parts_mut(dst, cap) };
    buf[..pre].copy_from_slice(&s.config[..pre]);
    let pkt = &mut buf[pre..pre + n];
    if s.nal_len == 4 || s.nal_len == 0 {
        m.read8(0, pkt, 0)?;
        // avcC's 4-byte lengths become start codes where they are
        let mut i = 0;
        while s.nal_len == 4 && i + 4 <= n {
            let len = u32::from_be_bytes([pkt[i], pkt[i + 1], pkt[i + 2], pkt[i + 3]]) as usize;
            pkt[i..i + 4].copy_from_slice(&[0, 0, 0, 1]);
            i += 4 + len;
        }
        if i > n {
            return Err(KERR_CORRUPT);
        }
        s.need_config = false;
        return Ok((pre + n) as u32);
    }
    // 1- or 2-byte lengths grow by the start codes: through a copy
    let mut out = Vec::new();
    avcc_to_annexb(&m.read8_vec(0)?, s.nal_len, &mut out).ok_or(KERR_CORRUPT)?;
    if pre + out.len() > cap {
        return Err(KERR_TOO_BIG);
    }
    buf[pre..pre + out.len()].copy_from_slice(&out);
    s.need_config = false;
    Ok((pre + out.len()) as u32)
}

/// SHARED: the header; the picture's chunk handle (VENUSD's) to complete with. The CPU's caches are made current
/// only for a client that reads with the CPU: Venus wrote the picture, a device reads it from memory as it is.
fn lend(v: &Venus, d: &Decoder, m: &Message, slot: usize, pts_us: i64) -> Result<i32, i32> {
    let (l, (x, y, w, h)) = d.layout();
    let b = d.picture(slot).filter(|_| slot < 64).ok_or(KERR_CORRUPT)?;
    let sh = Shared {
        picture: Picture {
            width: w,
            height: h,
            stride: l.stride,
            pts_us,
        },
        slot: slot as u32,
        x,
        y,
        uv_offset: l.uv_offset,
        size: b.size,
    };
    m.write8(0, &sh.to_bytes(), 0).map_err(|_| KERR_ARGUMENT)?;
    if m.int(3) & shared::CPU != 0 {
        v.sync(b.iova, b.size, SYNC_FOR_CPU);
    }
    Ok(b.handle)
}

/// PICTURE: the header, then the visible Y and CbCr rows straight from the picture buffer.
fn write_picture(v: &Venus, d: &Decoder, m: &Message, slot: usize, pts_us: i64) -> i32 {
    let (l, (x, y, w, h)) = d.layout();
    let Some(b) = d.picture(slot) else {
        return KERR_CORRUPT;
    };
    let p = Picture {
        width: w,
        height: h,
        stride: l.stride,
        pts_us,
    };
    let (ny, nuv) = p.planes();
    if m.write8(0, &p.to_bytes(), 0).is_err() {
        return KERR_ARGUMENT;
    }
    if m.des_max_len(1).unwrap_or(0) < ny || m.des_max_len(2).unwrap_or(0) < nuv {
        return KERR_OVERFLOW;
    }
    let (hz, t0) = (time::fast_counter_hz(), time::fast_counter());
    v.sync(b.iova, b.size, SYNC_FOR_CPU);
    let t1 = time::fast_counter();
    let (stride, x, y) = (l.stride as usize, x as usize, y as usize);
    let (yo, uvo) = (
        y * stride + x,
        l.uv_offset as usize + y / 2 * stride + (x & !1),
    );
    if uvo + nuv > b.size as usize || yo + ny > l.uv_offset as usize {
        return KERR_CORRUPT;
    }
    // SAFETY: both ranges are inside the picture buffer (checked above), mapped for b.size bytes
    let (py, puv) = unsafe {
        let base = b.base as *const u8;
        (
            core::slice::from_raw_parts(base.add(yo), ny),
            core::slice::from_raw_parts(base.add(uvo), nuv),
        )
    };
    let r = match m.write8(1, py, 0).and_then(|_| m.write8(2, puv, 0)) {
        Ok(()) => 1,
        Err(e) => e,
    };
    // the cost of handing a picture over, per 60 (WB10h: 1080p must leave room for 30 fps)
    let t2 = time::fast_counter();
    let (ds, dc) = (time::counter_us(t0, t1, hz), time::counter_us(t1, t2, hz));
    let sync = COST[0].fetch_add(ds, Relaxed) + ds;
    let copy = COST[1].fetch_add(dc, Relaxed) + dc;
    if COST[2].fetch_add(1, Relaxed) == 59 {
        dprintln!(
            "[venusd] picture hand-over: sync {} us, copy {} us ({} KB) per picture",
            sync / 60,
            copy / 60,
            (ny + nuv) / 1024
        );
        COST.iter().for_each(|c| c.store(0, Relaxed));
    }
    r
}

static COST: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];

impl Service for Video {
    type Session = u32;

    fn connect(&mut self, v: TVersion) -> Result<u32, i32> {
        if v.major as i8 != neovideo::VERSION.0 {
            return Err(KERR_NOT_SUPPORTED);
        }
        self.next_session += 1;
        Ok(self.next_session)
    }

    fn message(&mut self, session: &mut u32, msg: Message) {
        let me = *session;
        if msg.function() == op::OPEN {
            return self.open(me, msg);
        }
        let Some(s) = self.stream.as_mut().filter(|s| s.owner == me) else {
            return msg.complete(KERR_ARGUMENT); // no OPEN on this session, or it went idle and lost Venus
        };
        s.active_at = time::millis();
        match msg.function() {
            op::DECODE | op::DRAIN if s.input.is_none() => s.input = Some(msg),
            op::PICTURE | op::SHARED if s.picture.is_none() => s.picture = Some(msg),
            op::RELEASE => {
                let slot = msg.int(0) as u32;
                if slot < 64 && s.lent >> slot & 1 != 0 {
                    s.lent &= !(1 << slot);
                    let r = s.dec.release(&mut self.venus, slot as usize);
                    msg.complete(r.err().unwrap_or(0));
                } else {
                    msg.complete(KERR_ARGUMENT);
                }
            }
            op::FLUSH if s.flush.is_none() => {
                for (slot, _) in s.ready.drain(..) {
                    let _ = s.dec.release(&mut self.venus, slot);
                }
                (s.ended, s.need_config) = (false, true);
                match s.dec.flush(&mut self.venus) {
                    Ok(()) => s.flush = Some(msg),
                    Err(e) => msg.complete(e),
                }
            }
            _ => msg.complete(KERR_IN_USE),
        }
        self.step();
    }

    fn disconnect(&mut self, session: u32) -> core::ops::ControlFlow<()> {
        self.close(session);
        core::ops::ControlFlow::Continue(())
    }
}

/// Venus's interrupt as a request (op 9): armed once, ready when the kernel completed it.
struct Irq {
    status: TRequestStatus,
    armed: bool,
}

impl Irq {
    fn arm(&mut self) {
        if self.armed {
            return;
        }
        self.status = TRequestStatus::pending();
        let mut io = sys::Io {
            a: crate::OP_WAIT,
            ..sys::Io::default()
        };
        let s = (&self.status as *const TRequestStatus).cast_mut().cast();
        // SAFETY: `self` is boxed and outlives the request: run() never returns while it is armed.
        let r = unsafe { sys::hal(sys::VENUS, (&mut io as *mut sys::Io).cast(), s) };
        self.armed = r >= 0;
    }
}

/// Ready once the armed interrupt request completed.
struct IrqDone<'a>(&'a Irq);

impl Future for IrqDone<'_> {
    type Output = ();
    fn poll(self: core::pin::Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        if self.0.armed && !self.0.status.is_pending() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// Another VENUSD serves NeoVideo.
/// NeoVideo's name, or `None` (logged) when another VENUSD has it.
pub fn claim() -> Option<Server> {
    match Server::create(neovideo::NAME) {
        Ok(s) => Some(s),
        Err(e) => {
            dprintln!("[venusd] NeoVideo name taken ({}): exiting", e);
            None
        }
    }
}

pub fn run(server: Server, venus: Venus) -> i32 {
    dprintln!("[venusd] serving NeoVideo");
    let mut video = Video {
        venus,
        next_session: 0,
        stream: None,
        closing: None,
        next: None,
    };
    let mut irq = Box::new(Irq {
        status: TRequestStatus::pending(),
        armed: false,
    });
    rt::block_on(async {
        let mut receive = pin!(server.receive());
        loop {
            let busy = video.stream.is_some() || video.closing.is_some();
            let got = if busy {
                irq.arm();
                let venus = rt::select(IrqDone(&irq), e32::time::delay(TICK_US));
                match rt::select(receive.as_mut(), venus).await {
                    Either::Left(r) => Some(r),
                    Either::Right(_) => None,
                }
            } else {
                Some(receive.as_mut().await)
            };
            if irq.armed && !irq.status.is_pending() {
                irq.armed = false;
            }
            match got {
                Some(Ok(msg)) => {
                    receive.set(server.receive());
                    let _ = server::dispatch(&mut video, msg);
                }
                Some(Err(e)) => {
                    dprintln!("[venusd] receive failed ({})", e);
                    receive.set(server.receive());
                }
                None => {}
            }
            video.step();
        }
    })
}
