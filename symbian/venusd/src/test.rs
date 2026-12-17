// SPDX-License-Identifier: Apache-2.0
//! VN5's phone test: `venusd --test-decode <file> [frames]` decodes a file on Venus and logs what came out.
//! - `.ivf` (`ffmpeg -i clip.webm -c:v copy clip.ivf`): VP9 frames;
//! - anything else: H.264 Annex B (`ffmpeg -i clip.mp4 -c:v copy -bsf:v h264_mp4toannexb -an clip.h264`), split into
//!   access units.
//!
//! Each picture's checksum (FNV-1a over the visible Y rows, then CbCr) is logged for the first 8 and every 30th, so a
//! software decode of the same file can be compared (H.264 is bit-exact). The first picture is written to
//! `C:\venus0.nv12` (visible size, Y then CbCr). At the end: pictures, time, frame rate, the first picture's delay.

use crate::port::{SYNC_FOR_CPU, Venus, perf};
use crate::wait_irq;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use e32::fs::{File, Fs, mode};
use e32::{dprintln, time};
use hfi::vdec::{Codec, Decoder, Out, State, access_units};

const SESSION: u32 = 0x5e55_0001;
/// No message for this long: the test stops and says where the session was.
const STALL_MS: u64 = 5000;

pub(crate) fn read_file(path: &str) -> Result<Vec<u8>, i32> {
    let fs = Fs::connect()?;
    let f = File::open(&fs, path, mode::READ | mode::SHARE_READERS_ONLY)?;
    let mut data = Vec::new();
    let mut buf = alloc::vec![0u8; 0x10000];
    loop {
        let n = f.read_at64(data.len() as u64, &mut buf)?;
        if n == 0 {
            return Ok(data);
        }
        data.extend_from_slice(&buf[..n]);
    }
}

/// The codec, the size if the file says it, and each frame's (start, end) in the file.
pub(crate) type Feed = (Codec, u32, u32, Vec<(usize, usize)>);

/// The frames to feed. IVF: a 32-byte header, then 12-byte frame headers.
pub(crate) fn frames(data: &[u8]) -> Option<Feed> {
    if data.starts_with(b"DKIF") {
        if data.get(8..12) != Some(b"VP90") {
            return None;
        }
        let le16 = |i: usize| u16::from_le_bytes([data[i], data[i + 1]]) as u32;
        let (w, h) = (le16(12), le16(14));
        let mut v = Vec::new();
        let mut i = u16::from_le_bytes([data[6], data[7]]) as usize;
        while i + 12 <= data.len() {
            let n = u32::from_le_bytes(data[i..i + 4].try_into().ok()?) as usize;
            let end = (i + 12 + n).min(data.len());
            v.push((i + 12, end));
            i = end;
        }
        return Some((Codec::Vp9, w, h, v));
    }
    Some((Codec::H264, 0, 0, access_units(data)))
}

pub fn fnv(mut h: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    h
}

/// The visible picture of slot `slot`: (checksum, NV12 bytes if `keep`).
fn picture(v: &Venus, d: &Decoder, slot: usize, keep: bool) -> (u32, Vec<u8>) {
    let (l, (x, y, w, h)) = d.layout();
    let Some(b) = d.picture(slot) else {
        return (0, Vec::new());
    };
    v.sync(b.iova, b.size, SYNC_FOR_CPU);
    // SAFETY: the buffer is mapped in this process for b.size bytes; the rows read are inside the coded layout.
    let all = unsafe { core::slice::from_raw_parts(b.base as *const u8, b.size as usize) };
    let (stride, mut sum, mut out) = (l.stride as usize, 0x811c_9dc5, Vec::new());
    let (x, y, w, h) = (x as usize, y as usize, w as usize, h as usize);
    let rows = (0..h)
        .map(|r| (y + r) * stride + x)
        .map(|o| &all[o..o + w])
        .chain(
            (0..h.div_ceil(2))
                .map(|r| l.uv_offset as usize + (y / 2 + r) * stride + (x & !1))
                .map(|o| &all[o..o + w.div_ceil(2) * 2]),
        );
    for row in rows {
        sum = fnv(sum, row);
        if keep {
            out.extend_from_slice(row);
        }
    }
    (sum, out)
}

pub fn run(v: &mut Venus, path: &str, max: u32) -> i32 {
    let data = match read_file(path) {
        Ok(d) => d,
        Err(e) => {
            dprintln!("[venusd] test: can't read {} ({})", path, e);
            return e;
        }
    };
    let Some((codec, w, h, units)) = frames(&data) else {
        dprintln!("[venusd] test: {} isn't H.264 Annex B or VP9 IVF", path);
        return -5;
    };
    dprintln!(
        "[venusd] test: {} ({} bytes): {:?} {}x{}, {} frames to feed (at most {})",
        path,
        data.len(),
        codec,
        w,
        h,
        units.len(),
        max
    );
    let mut d = Decoder::new(SESSION, codec, w, h);
    perf(1);
    if let Err(e) = d.open(v) {
        perf(0);
        return e;
    }
    let (t0, mut last) = (time::millis(), time::millis());
    let (mut fed, mut out, mut first, mut drained, mut sum_all) = (0usize, 0u32, 0u64, false, 0u32);
    let mut outs: VecDeque<Out> = VecDeque::new();
    loop {
        v.pump(|v, m| {
            if let Some(o) = d.on_msg(v, m) {
                outs.push_back(o);
            }
        });
        let mut progress = !outs.is_empty();
        while let Some(o) = outs.pop_front() {
            match o {
                Out::Configured => {
                    let (l, crop) = d.layout();
                    dprintln!(
                        "[venusd] test: configured {:?}, stride {} rows {}, crop {:?}, {} KB of buffers, {} ms",
                        d.seq(),
                        l.stride,
                        l.y_rows,
                        crop,
                        d.memory() >> 10,
                        time::millis() - t0
                    );
                }
                Out::Frame {
                    slot,
                    pts_us,
                    flags,
                } => {
                    if out == 0 {
                        first = time::millis() - t0;
                    }
                    let (sum, nv12) = picture(v, &d, slot, out == 0);
                    sum_all = fnv(sum_all, &sum.to_le_bytes());
                    if out < 8 || out % 30 == 0 {
                        dprintln!(
                            "[venusd] test: picture {} pts {} flags {:#x} sum {:08x}",
                            out,
                            pts_us,
                            flags,
                            sum
                        );
                    }
                    if out == 0 {
                        save(&nv12);
                    }
                    out += 1;
                    let _ = d.release(v, slot);
                }
                Out::End => {
                    dprintln!("[venusd] test: end of stream");
                    drained = true;
                }
            }
        }
        if drained || out >= max {
            break;
        }
        // feed every free input
        while let Some((i, b)) = d.input() {
            if fed >= units.len() || fed as u32 >= max + 16 {
                if d.drain(v).is_ok() {
                    dprintln!("[venusd] test: {} frames fed, draining", fed);
                }
                break;
            }
            let (s, e) = units[fed];
            let n = (e - s).min(b.size as usize);
            // SAFETY: the input buffer is mapped for b.size bytes (uncached, written once)
            unsafe { core::ptr::copy_nonoverlapping(data[s..].as_ptr(), b.base as *mut u8, n) };
            if d.queue(v, i, n as u32, fed as i64 * 33_333, 0).is_err() {
                break;
            }
            fed += 1;
            progress = true;
        }
        if let State::Failed(e) = d.state() {
            dprintln!("[venusd] test: the session failed ({:#x})", e);
            break;
        }
        let now = time::millis();
        if progress {
            last = now;
        } else if now - last > STALL_MS {
            dprintln!(
                "[venusd] test: stalled {} ms: state {:?}, {} fed, {} out",
                STALL_MS,
                d.state(),
                fed,
                out
            );
            break;
        }
        wait_irq(20);
    }
    let ms = (time::millis() - t0).max(1);
    let fps = out as u64 * 100_000 / ms;
    dprintln!(
        "[venusd] test: {} pictures in {} ms = {}.{:02} fps; first after {} ms; checksum of sums {:08x}",
        out,
        ms,
        fps / 100,
        fps % 100,
        first,
        sum_all
    );
    close(v, &mut d);
    perf(0);
    if out > 0 { 0 } else { -20 }
}

/// End the session and wait for it (2 s), then free what is left.
pub fn close(v: &mut Venus, d: &mut Decoder) {
    let _ = d.close(v);
    let t0 = time::millis();
    while d.state() != State::Closed && time::millis() - t0 < 2000 {
        v.pump(|v, m| {
            d.on_msg(v, m);
        });
        if d.state() != State::Closed {
            wait_irq(20);
        }
    }
    if d.state() != State::Closed {
        dprintln!("[venusd] session close timed out: freeing its buffers");
        d.free(v);
    }
    dprintln!("[venusd] session closed");
}

fn save(nv12: &[u8]) {
    let r = Fs::connect().and_then(|fs| {
        let f = File::replace(&fs, "C:\\venus0.nv12", mode::WRITE)?;
        f.write(nv12)
    });
    dprintln!(
        "[venusd] test: C:\\venus0.nv12 ({} bytes) -> {:?}",
        nv12.len(),
        r
    );
}
