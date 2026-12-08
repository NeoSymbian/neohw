// SPDX-License-Identifier: Apache-2.0
//! VENUSD.EXE (docs hardware/venus.md VN1-VN2): brings Venus, the video codec, up and exits. It streams
//! vendor_a's `firmware/venus.mdt` + `venus.bNN` to the kernel (HAL 0x4e2c, `qcom_venus.cpp`), which powers Venus and
//! has TrustZone authenticate and start it (PAS 9); then it turns vcodec0 on and off once and logs each state.
//! Run from fshell (`venusd`); a second run stops Venus and loads it again. Nothing starts it at boot.
//! It becomes the HFI driver in VN4.
#![no_std]
extern crate alloc;

use alloc::format;
use alloc::vec;
use e32::{dprintln, time};
use sys::mdt::{loadable, phdrs};
use sys::{ADSP_STATE, Io, VENUS, Vendor, ext4_err, hal, hal_io};

const CHUNK: usize = 0x1_0000;
const KERR_IN_USE: i32 = -14;

fn venus(op: u32, seg: usize, offset: u32, data: &[u8]) -> i32 {
    // SAFETY: VENUS reads data.len() bytes from the live slice during the synchronous call.
    unsafe {
        hal_io(
            VENUS,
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

/// {step, error, WRAPPER_HW_VERSION, CPU_CS_SCIACMDARG0}
fn state() -> Io {
    // SAFETY: op 3 writes the state back into the Io it was given; no buffer.
    let (r, io) = unsafe {
        hal_io(
            VENUS,
            Io {
                a: 3,
                ..Io::default()
            },
        )
    };
    if r < 0 {
        dprintln!("[venusd] state failed ({})", r);
    }
    io
}

fn log_state(what: &str) {
    let s = state();
    dprintln!(
        "[venusd] {}: step {} error {} version {:#010x} ctrl status {:#010x}",
        what,
        s.a,
        s.b as i32,
        s.len,
        s.buf
    );
}

/// The kernel has one PAS loader: wait out an ADSP load (AdspState step 1) for up to 30 s.
fn wait_adsp() {
    let t0 = time::millis();
    loop {
        let mut s = [0u32; 4];
        // SAFETY: ADSP_STATE writes the live four-word array and takes no second argument.
        let r = unsafe { hal(ADSP_STATE, s.as_mut_ptr().cast(), core::ptr::null_mut()) };
        if r < 0 || s[0] != 1 || time::millis() - t0 > 30_000 {
            return;
        }
        time::sleep(200_000);
    }
}

fn load() -> Result<u64, i32> {
    let mut fs = ext4ro::Fs::open(Vendor).map_err(ext4_err)?;
    let f = fs.find("firmware/venus.mdt").map_err(ext4_err)?;
    let mdt = fs.read(&f).map_err(ext4_err)?;
    let ph = phdrs(&mdt).ok_or(-20)?;
    let mut r = venus(0, 0, 0, &mdt);
    for _ in 0..10 {
        if r != KERR_IN_USE {
            break;
        }
        // another PAS load holds the loader (HWHUB's ADSP): stop our half-start, wait, retry
        venus(4, 0, 0, &[]);
        wait_adsp();
        time::sleep(500_000);
        r = venus(0, 0, 0, &mdt);
    }
    if r < 0 {
        return Err(r);
    }
    let mut buf = vec![0u8; CHUNK];
    let mut bytes = 0u64;
    for (i, p) in ph.iter().enumerate() {
        if !loadable(p) {
            continue;
        }
        let f = fs
            .find(&format!("firmware/venus.b{i:02}"))
            .map_err(ext4_err)?;
        if f.size < p.1 as u64 {
            return Err(-20);
        }
        let mut off = 0u64;
        while off < p.1 as u64 {
            let want = (p.1 as u64 - off).min(CHUNK as u64) as usize;
            let n = fs.read_at(&f, off, &mut buf[..want]).map_err(ext4_err)?;
            if n != want {
                return Err(-20);
            }
            let r = venus(1, i, off as u32, &buf[..n]);
            if r < 0 {
                dprintln!("[venusd] segment {} at {} failed ({})", i, off, r);
                return Err(r);
            }
            off += n as u64;
            bytes += n as u64;
        }
    }
    let r = venus(2, 0, 0, &[]);
    if r < 0 { Err(r) } else { Ok(bytes) }
}

fn main() -> i32 {
    log_state("start");
    if state().a != 0 {
        dprintln!("[venusd] stop first -> {}", venus(4, 0, 0, &[]));
    }
    wait_adsp();
    let t0 = time::millis();
    match load() {
        Ok(n) => dprintln!(
            "[venusd] {} bytes loaded, authenticated and started in {} ms",
            n,
            time::millis() - t0
        ),
        Err(e) => {
            dprintln!("[venusd] load failed ({})", e);
            log_state("failed");
            venus(4, 0, 0, &[]);
            return e;
        }
    }
    log_state("running");
    dprintln!("[venusd] vcodec0 on -> {}", venus(5, 0, 1, &[]));
    log_state("vcodec0 on");
    dprintln!("[venusd] vcodec0 off -> {}", venus(5, 0, 0, &[]));
    0
}

e32::main!(main);
