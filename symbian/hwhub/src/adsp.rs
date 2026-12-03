// SPDX-License-Identifier: Apache-2.0
//! The ADSP, the audio DSP (docs/hardware/modem.md C6): its firmware from vendor_a (the Pixel) or modem_a `IMAGE/`
//! (the OnePlus 6T, docs fajita.md OP12a) streamed to the kernel, which has
//! TrustZone authenticate and start it (HAL AdspLoad, PAS 1), then its two GLINK channels: IPCRTR (QRTR, the same
//! router as the modem's: the audio PD asks our locator for avs/audio) and APR (the audio services).
//! The load runs in steps of the daemon's loop (256 KB each), so NeoHub and the modem keep being served.

use crate::NOT_READY;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use e32::{dprintln, time};
use sys::{ADSP_LOAD, ADSP_STATE, CHAN_RECV, CHAN_SEND, Io, Vendor, fw_read, hal, hal_io};

/// the kernel's receive rings: the ADSP's IPCRTR and APR
pub const RING_QRTR: u32 = 1;
const CHUNK: usize = 0x1_0000;
const STEP_BYTES: usize = 0x4_0000;
const BOOT_TIMEOUT_MS: u64 = 15_000;
/// AdspState step once the ADSP runs and its channels are open (qcom_adsp.cpp)
const STEP_RUNNING: u32 = 3;

/// (p_type, p_filesz, p_memsz, p_flags) of a program header
type Phdr = (u32, u32, u32, u32);

pub struct Load {
    /// vendor_a's `firmware/adsp.*`, or None: modem_a's `IMAGE/ADSP.*` through FwRead
    fs: Option<ext4ro::Fs<Vendor>>,
    phdrs: Vec<Phdr>,
    seg: usize,
    file: Option<ext4ro::Inode>,
    /// the current modem_a segment file's size (FwRead)
    image_size: Option<u64>,
    offset: u64,
    buf: Vec<u8>,
    bytes: u64,
}

pub enum Adsp {
    Idle,
    Loading(alloc::boxed::Box<Load>),
    /// authenticated; waiting for ready and the channels, since t0
    Booting(u64),
    Up,
    /// the kernel still holds a load a previous HWHUB left (KErrInUse at the start): stop it once, then retry
    Stale,
    Failed,
}

fn adsp_load(op: u32, seg: usize, offset: u32, data: &[u8]) -> i32 {
    // SAFETY: The segment bytes stay alive while ADSP_LOAD reads their declared length.
    unsafe {
        hal_io(
            ADSP_LOAD,
            Io {
                a: op | (seg as u32) << 8,
                b: offset,
                len: data.len() as u32,
                buf: data.as_ptr() as u32,
            },
        )
    }
    .0
}

/// step, error, SMP2P slave-kernel bits, open channels (bit 0 IPCRTR, bit 1 APR)
pub fn processor_state() -> Result<[u32; 4], i32> {
    let mut s = [0u32; 4];
    // SAFETY: ADSP_STATE writes the live four-word array and takes no second argument.
    let r = unsafe { hal(ADSP_STATE, s.as_mut_ptr().cast(), core::ptr::null_mut()) };
    if r < 0 { Err(r) } else { Ok(s) }
}

/// The program headers of an ELF32 .mdt (only what the load needs).
fn phdrs(mdt: &[u8]) -> Option<Vec<Phdr>> {
    let w = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(mdt.get(at..at + 4)?.try_into().ok()?))
    };
    if mdt.get(..4)? != b"\x7fELF" {
        return None;
    }
    let (phoff, phnum) = (
        w(28)? as usize,
        u16::from_le_bytes(mdt.get(44..46)?.try_into().ok()?) as usize,
    );
    (0..phnum)
        .map(|i| {
            let at = phoff + 32 * i;
            Some((w(at)?, w(at + 16)?, w(at + 20)?, w(at + 24)?))
        })
        .collect()
}

/// modem_a's name for segment `seg` (FAT 8.3, as the 6T keeps it)
fn image_segment(seg: usize) -> alloc::string::String {
    format!("IMAGE/ADSP.B{seg:02}")
}

/// The whole of a small modem_a file (the .mdt: a few KB) through FwRead.
fn image_file(path: &str) -> Result<Vec<u8>, i32> {
    let size = fw_read(path, 0, &mut [])?;
    if size > CHUNK {
        return Err(-9); // KErrOverflow
    }
    let mut d = vec![0u8; size];
    let n = fw_read(path, 0, &mut d)?;
    d.truncate(n);
    Ok(d)
}

/// What the kernel copies: PT_LOAD, not the hash segment, with file data (its zero tail the kernel fills).
fn loadable(p: &Phdr) -> bool {
    p.0 == 1 && p.3 & (7 << 24) != 2 << 24 && p.1 > 0 && p.2 > 0
}

impl Adsp {
    /// The .mdt to the kernel (init_image); then the segments follow in steps.
    fn begin() -> Result<Load, i32> {
        let io = |e: ext4ro::Error| match e {
            ext4ro::Error::Io(e) => e,
            _ => -20, // KErrCorrupt
        };
        let vendor = ext4ro::Fs::open(Vendor).map_err(io).and_then(|mut fs| {
            let f = fs.find("firmware/adsp.mdt").map_err(io)?;
            let mdt = fs.read(&f).map_err(io)?;
            Ok((fs, mdt))
        });
        let (fs, mdt) = match vendor {
            Ok((fs, mdt)) => (Some(fs), mdt),
            Err(e) => {
                dprintln!(
                    "[hwhub] adsp: no vendor_a firmware/adsp.mdt ({e}); trying modem_a IMAGE/ADSP.MDT"
                );
                (None, image_file("IMAGE/ADSP.MDT")?)
            }
        };
        let phdrs = phdrs(&mdt).ok_or(-20)?;
        let r = adsp_load(0, 0, 0, &mdt);
        if r < 0 {
            return Err(r);
        }
        Ok(Load {
            fs,
            phdrs,
            seg: 0,
            file: None,
            image_size: None,
            offset: 0,
            buf: vec![0u8; CHUNK],
            bytes: 0,
        })
    }

    /// One step: start, a slice of the segments, or the wait for the ADSP to come up.
    pub fn step(&mut self) {
        match self {
            Adsp::Idle => match Self::begin() {
                Ok(l) => {
                    dprintln!(
                        "[hwhub] adsp: loading the firmware ({} program headers)",
                        l.phdrs.len()
                    );
                    *self = Adsp::Loading(alloc::boxed::Box::new(l));
                }
                Err(e) => {
                    dprintln!("[hwhub] adsp: no start ({})", e);
                    *self = if e == crate::err::KERR_IN_USE {
                        Adsp::Stale
                    } else {
                        Adsp::Failed
                    };
                }
            },
            Adsp::Loading(l) => match l.more() {
                Ok(false) => {}
                Ok(true) => {
                    let r = adsp_load(2, 0, 0, &[]);
                    dprintln!(
                        "[hwhub] adsp: {} bytes loaded; authenticate and start -> {}",
                        l.bytes,
                        r
                    );
                    *self = if r < 0 {
                        Adsp::Failed
                    } else {
                        Adsp::Booting(time::millis())
                    };
                }
                Err(e) => {
                    dprintln!(
                        "[hwhub] adsp: load failed at segment {} offset {} ({})",
                        l.seg,
                        l.offset,
                        e
                    );
                    *self = Adsp::Failed;
                }
            },
            Adsp::Booting(t0) => {
                let s = match processor_state() {
                    Ok(s) => s,
                    Err(e) => {
                        dprintln!("[hwhub] adsp: state read failed ({})", e);
                        *self = Adsp::Failed;
                        return;
                    }
                };
                if s[1] != 0 {
                    dprintln!(
                        "[hwhub] adsp: boot failed (step {}, error {})",
                        s[0],
                        s[1] as i32
                    );
                    *self = Adsp::Failed;
                } else if s[0] >= STEP_RUNNING && s[3] == 3 {
                    dprintln!(
                        "[hwhub] adsp: running after {} ms; IPCRTR and APR open",
                        time::millis() - *t0
                    );
                    *self = Adsp::Up;
                } else if time::millis() - *t0 > BOOT_TIMEOUT_MS {
                    dprintln!(
                        "[hwhub] adsp: not up after 15 s (step {}, slave-kernel {:#x})",
                        s[0],
                        s[2]
                    );
                    *self = Adsp::Failed;
                }
            }
            Adsp::Up | Adsp::Stale | Adsp::Failed => {}
        }
    }

    /// Not up or failed yet: loading or booting.
    pub fn busy(&self) -> bool {
        matches!(self, Adsp::Idle | Adsp::Loading(_) | Adsp::Booting(_))
    }
}

impl Load {
    /// Up to STEP_BYTES more of the segments; true when all are in.
    fn more(&mut self) -> Result<bool, i32> {
        let io = |e: ext4ro::Error| match e {
            ext4ro::Error::Io(e) => e,
            _ => -20,
        };
        let mut sent = 0;
        while sent < STEP_BYTES {
            while self.seg < self.phdrs.len() && !loadable(&self.phdrs[self.seg]) {
                self.seg += 1;
            }
            if self.seg >= self.phdrs.len() {
                return Ok(true);
            }
            let filesz = self.phdrs[self.seg].1 as u64;
            let want = (filesz - self.offset).min(CHUNK as u64) as usize;
            let n = match &mut self.fs {
                Some(fs) => {
                    if self.file.is_none() {
                        let f = fs
                            .find(&format!("firmware/adsp.b{:02}", self.seg))
                            .map_err(io)?;
                        if f.size < filesz {
                            return Err(-20);
                        }
                        self.file = Some(f);
                    }
                    let f = self.file.clone().ok_or(NOT_READY)?;
                    fs.read_at(&f, self.offset, &mut self.buf[..want])
                        .map_err(io)?
                }
                None => {
                    let path = image_segment(self.seg);
                    if self.image_size.is_none() {
                        let size = fw_read(&path, 0, &mut [])? as u64;
                        if size < filesz {
                            return Err(-20);
                        }
                        self.image_size = Some(size);
                    }
                    fw_read(&path, self.offset as usize, &mut self.buf[..want])?
                }
            };
            if n != want {
                return Err(-20);
            }
            let r = adsp_load(1, self.seg, self.offset as u32, &self.buf[..n]);
            if r < 0 {
                return Err(r);
            }
            self.offset += n as u64;
            self.bytes += n as u64;
            sent += n;
            if self.offset >= filesz {
                self.seg += 1;
                self.file = None;
                self.image_size = None;
                self.offset = 0;
            }
        }
        Ok(false)
    }
}

/// One message from kernel ring `ring` into `buf`: its length, or None when the ring is empty.
pub fn recv(ring: u32, buf: &mut [u8]) -> Option<usize> {
    // SAFETY: CHAN_RECV writes at most buf.len() bytes to the live receive slice.
    let (r, _) = unsafe {
        hal_io(
            CHAN_RECV,
            Io {
                a: ring,
                b: 0,
                len: buf.len() as u32,
                buf: buf.as_mut_ptr() as u32,
            },
        )
    };
    if r == NOT_READY {
        return None;
    }
    if r < 0 {
        dprintln!("[hwhub] adsp: receive on ring {} failed ({})", ring, r);
        return None;
    }
    Some(r as usize)
}

/// One ADSP send attempt; the router's shared ordered outbox retries essential traffic.
pub fn send(ring: u32, data: &[u8]) -> Result<(), i32> {
    // SAFETY: CHAN_SEND reads data.len() bytes from the live packet slice.
    let (r, _) = unsafe {
        hal_io(
            CHAN_SEND,
            Io {
                a: ring,
                b: 0,
                len: data.len() as u32,
                buf: data.as_ptr() as u32,
            },
        )
    };
    if r < 0 { Err(r) } else { Ok(()) }
}
