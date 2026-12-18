// SPDX-License-Identifier: Apache-2.0
//! VN5's zero-copy check: `venusd --test-client <file> [frames] [fps] [hold]` decodes a file through NeoVideo's
//! SHARED pictures, as the display (DP5) and the GPU (GX9) will take them: a chunk handle per picture, held until
//! RELEASE. It is a client of the VENUSD that serves NeoVideo (started here when none runs), in another process.
//!
//! - `fps` 0 (the default) feeds as fast as Venus takes it: the decode rate. `fps` 30 feeds in real time: the CPU
//!   use and the latency at a player's load.
//! - `hold` (default 2; 0: none) pictures stay with the client, as a display keeps the one on screen and the next; the
//!   oldest goes back each time.
//! - The first 8 and every 30th picture are read with the CPU (SHARED's CPU flag) and checksummed like
//!   `--test-decode` (FNV-1a over the visible Y rows, then CbCr): both runs' lines must match.
//! - At the end: pictures, time, rate, latency (DECODE's completion to the picture's arrival, so B-frame reordering
//!   counts) and this thread's CPU time. VENUSD logs its own CPU time when the session closes.

use crate::test::{fnv, frames, read_file};
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use e32::chunk::Chunk;
use e32::ipc::{Session, TIpcArgs, TVersion};
use e32::sys::{TPtr8, TPtrC8};
use e32::{dprintln, time};
use hfi::vdec::{Codec, annexb_to_avcc};
use neovideo::{END, Shared, op, shared};

/// The frame times the test stamps (30 fps), so a picture's pts gives its frame number.
const FRAME_US: i64 = 33_333;

/// NeoVideo, starting a serving VENUSD when none runs (it boots Venus in about 1 s).
fn connect() -> Result<Session, i32> {
    let (major, minor, build) = neovideo::VERSION;
    let v = TVersion {
        major: major as u8,
        minor: minor as u8,
        build: build as u16,
    };
    if let Ok(s) = Session::connect(neovideo::NAME, v) {
        return Ok(s);
    }
    let p = e32::process::Process::spawn("VENUSD.EXE", "")?;
    p.resume();
    for _ in 0..100 {
        time::sleep(100_000);
        if let Ok(s) = Session::connect(neovideo::NAME, v) {
            return Ok(s);
        }
        if let Some((_, r)) = p.exit_info() {
            return Err(r.min(-1));
        }
    }
    Err(-33)
}

struct Run {
    s: Session,
    /// each slot's chunk, mapped once (a display or GPU imports each once too)
    chunks: Vec<Option<Chunk>>,
    held: VecDeque<u32>,
    hold: usize,
    /// when each frame's DECODE completed (ms)
    sent: Vec<u64>,
    latency: Vec<u32>,
    out: u32,
    sum_all: u32,
    bad: u32,
}

impl Run {
    /// One SHARED: Ok(true) with a picture, Ok(false) with none (no wait), Err(END) after the last.
    fn picture(&mut self, wait: bool) -> Result<bool, i32> {
        let cpu = self.out < 8 || self.out % 30 == 0;
        let mut h = [0u8; Shared::SIZE];
        let mut hd = TPtr8::new(&mut h);
        let mut a = TIpcArgs::new();
        let flags = if wait { shared::WAIT } else { 0 } | if cpu { shared::CPU } else { 0 };
        a.des8(0, &mut hd).int(3, flags);
        let r = self.s.send_receive(op::SHARED, &a)?;
        if r == 0 {
            return Ok(false);
        }
        if r == END {
            return Err(END);
        }
        let now = time::millis();
        let chunk = Chunk::from_handle(r); // closed below unless it is the slot's first
        let Some(p) = Shared::from_bytes(&h) else {
            dprintln!("[venusd] client: bad picture header");
            self.bad += 1;
            return Ok(true);
        };
        let slot = p.slot as usize;
        if self.chunks.len() <= slot {
            self.chunks.resize_with(slot + 1, || None);
        }
        if self.chunks[slot].is_none() {
            self.chunks[slot] = Some(chunk);
        }
        let frame = (p.picture.pts_us / FRAME_US) as usize;
        if let Some(&t) = self.sent.get(frame) {
            self.latency.push((now - t) as u32);
        }
        if cpu {
            let base = self.chunks[slot]
                .as_ref()
                .map_or(core::ptr::null(), |c| c.base());
            let sum = checksum(base, &p);
            self.sum_all = fnv(self.sum_all, &sum.to_le_bytes());
            dprintln!(
                "[venusd] client: picture {} pts {} slot {} sum {:08x}",
                self.out,
                p.picture.pts_us,
                slot,
                sum
            );
        }
        self.out += 1;
        self.held.push_back(p.slot);
        while self.held.len() > self.hold {
            let old = self.held.pop_front().unwrap();
            self.release(old);
        }
        Ok(true)
    }

    fn release(&mut self, slot: u32) {
        let mut a = TIpcArgs::new();
        a.int(0, slot as i32);
        if let Err(e) = self.s.send_receive(op::RELEASE, &a) {
            dprintln!("[venusd] client: release {} -> {}", slot, e);
            self.bad += 1;
        }
    }
}

/// The visible picture's checksum, as `--test-decode` computes it.
fn checksum(base: *const u8, p: &Shared) -> u32 {
    if base.is_null() {
        return 0;
    }
    // SAFETY: the chunk is mapped for p.size bytes; Shared::from_bytes checked both planes lie inside it.
    let all = unsafe { core::slice::from_raw_parts(base, p.size as usize) };
    let (yo, uvo) = p.offsets();
    let (s, w, h) = (
        p.picture.stride as usize,
        p.picture.width as usize,
        p.picture.height as usize,
    );
    let rows = (0..h)
        .map(|r| &all[yo + r * s..yo + r * s + w])
        .chain((0..h.div_ceil(2)).map(|r| &all[uvo + r * s..uvo + r * s + w.div_ceil(2) * 2]));
    rows.fold(0x811c_9dc5, fnv)
}

pub fn run(path: &str, max: u32, fps: u32, hold: usize) -> i32 {
    let data = match read_file(path) {
        Ok(d) => d,
        Err(e) => {
            dprintln!("[venusd] client: can't read {} ({})", path, e);
            return e;
        }
    };
    let Some((codec, w, h, units)) = frames(&data) else {
        dprintln!("[venusd] client: {} isn't H.264 Annex B or VP9 IVF", path);
        return -5;
    };
    let s = match connect() {
        Ok(s) => s,
        Err(e) => {
            dprintln!("[venusd] client: no NeoVideo ({})", e);
            return e;
        }
    };
    // H.264: an avcC record with no parameter sets; they travel in the stream (in band), as length-prefixed NALs
    let (c, config): (i32, &[u8]) = match codec {
        Codec::H264 => (neovideo::codec::H264, &[1, 0x64, 0, 0x28, 0xff, 0xe0, 0]),
        Codec::Vp9 => (neovideo::codec::VP9, &[]),
    };
    let cfg = TPtrC8::new(config);
    let mut a = TIpcArgs::new();
    a.int(0, c)
        .int(1, (w.min(0xffff) | h.min(0xffff) << 16) as i32)
        .desc8(2, &cfg);
    let t_open = time::millis();
    if let Err(e) = s.send_receive(op::OPEN, &a) {
        dprintln!("[venusd] client: OPEN -> {}", e);
        return e;
    }
    let n = units.len().min(max as usize);
    dprintln!(
        "[venusd] client: {} {:?} {}x{}: {} frames at {} fps (0: as fast as it goes), holding {}; open {} ms",
        path,
        codec,
        w,
        h,
        n,
        fps,
        hold,
        time::millis() - t_open
    );
    let mut r = Run {
        s,
        chunks: Vec::new(),
        held: VecDeque::new(),
        hold,
        sent: Vec::with_capacity(n),
        latency: Vec::with_capacity(n),
        out: 0,
        sum_all: 0x811c_9dc5,
        bad: 0,
    };
    let (t0, cpu0) = (time::millis(), crate::cpu_us());
    let mut pkt = Vec::new();
    let mut err = 0;
    'feed: for (i, &(st, en)) in units[..n].iter().enumerate() {
        if fps > 0 {
            let due = t0 + i as u64 * 1000 / fps as u64;
            let now = time::millis();
            if due > now {
                time::sleep(((due - now) * 1000) as i32);
            }
        }
        let bytes = match codec {
            Codec::H264 => {
                pkt.clear();
                annexb_to_avcc(&data[st..en], &mut pkt);
                &pkt[..]
            }
            Codec::Vp9 => &data[st..en],
        };
        let d = TPtrC8::new(bytes);
        let (lo, hi) = neovideo::split_pts(i as i64 * FRAME_US);
        let mut a = TIpcArgs::new();
        a.desc8(0, &d).int(1, lo).int(2, hi);
        if let Err(e) = r.s.send_receive(op::DECODE, &a) {
            dprintln!("[venusd] client: DECODE {} -> {}", i, e);
            err = e;
            break;
        }
        r.sent.push(time::millis());
        loop {
            match r.picture(false) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    if e != END {
                        dprintln!("[venusd] client: SHARED -> {}", e);
                        err = e;
                    }
                    break 'feed;
                }
            }
        }
    }
    if err == 0 {
        match r.s.send_receive(op::DRAIN, &TIpcArgs::new()) {
            Ok(_) => loop {
                match r.picture(true) {
                    Ok(_) => {}
                    Err(END) => break,
                    Err(e) => {
                        dprintln!("[venusd] client: SHARED -> {}", e);
                        err = e;
                        break;
                    }
                }
            },
            Err(e) => err = e,
        }
    }
    let ms = (time::millis() - t0).max(1);
    let cpu = (crate::cpu_us() - cpu0) / 1000;
    while let Some(slot) = r.held.pop_front() {
        r.release(slot);
    }
    let rate = r.out as u64 * 100_000 / ms;
    r.latency.sort_unstable();
    let l = &r.latency;
    let pick = |q: usize| {
        l.get((l.len() * q / 100).min(l.len().saturating_sub(1)))
            .copied()
    };
    let avg = l.iter().map(|&x| x as u64).sum::<u64>() / (l.len().max(1) as u64);
    dprintln!(
        "[venusd] client: {} pictures in {} ms = {}.{:02} fps; latency avg {} p50 {:?} p95 {:?} max {:?} ms; \
         client cpu {} ms ({} %); {} slots; checksum of sampled sums {:08x}; {} errors",
        r.out,
        ms,
        rate / 100,
        rate % 100,
        avg,
        pick(50),
        pick(95),
        l.last(),
        cpu,
        cpu * 100 / ms as i64,
        r.chunks.len(),
        r.sum_all,
        r.bad
    );
    // the session closes when `r.s` drops: VENUSD logs its close line with its own CPU time
    if err != 0 {
        err
    } else if r.out == 0 || r.bad > 0 {
        -20
    } else {
        0
    }
}
