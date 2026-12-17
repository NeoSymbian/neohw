// SPDX-License-Identifier: Apache-2.0
//! VENUSD.EXE (docs hardware/venus.md VN1-VN4): brings Venus, the video codec, up and exits. It streams
//! vendor_a's `firmware/venus.mdt` + `venus.bNN` to the kernel (HAL 0x4e2c, `qcom_venus.cpp`), which powers Venus and
//! has TrustZone authenticate and start it (PAS 9); then it turns vcodec0 on and off once and logs each state.
//! VN4: it gives the firmware its HFI queues (a 3 MB uncached buffer in Venus's SMMU window, the `hfi` crate),
//! starts its control loop, sends SYS_INIT and asks for the image version, and logs the replies.
//! VN5: `venusd --test-decode C:\clip.h264 [frames]` (or a VP9 `.ivf`) decodes a file into NV12 and logs each
//! picture's checksum and the frame rate (`test.rs`). VN6: plain `venusd` stays up and serves NeoVideo (`serve.rs`).
//! `venusd --test-client C:\clip.h264 [frames] [fps] [hold]` decodes through NeoVideo's zero-copy pictures from
//! another process (`client.rs`).
//! Run from fshell; a second run stops Venus (which frees its buffers) and loads it again. Nothing starts it at boot.
#![no_std]
extern crate alloc;

mod client;
mod port;
mod serve;
mod test;

use alloc::format;
use alloc::vec;
use e32::chunk::Chunk;
use e32::request::wait_for_request;
use e32::sys::TRequestStatus;
use e32::{dprintln, time};
use hfi::{Mem, Msg, Queue, cmd, id};
use sys::mdt::{loadable, phdrs};
use sys::{ADSP_STATE, Io, VENUS, Vendor, ext4_err, hal, hal_io};

const CHUNK: usize = 0x1_0000;
const KERR_IN_USE: i32 = -14;
const KERR_TIMED_OUT: i32 = -33;

// HAL 0x4e2c's VN4 ops (kernel qcom_venus.h)
pub(crate) const OP_ALLOC: u32 = 6;
pub(crate) const OP_WAIT: u32 = 9;
const OP_CANCEL: u32 = 10;
const OP_READ: u32 = 11;
const OP_WRITE: u32 = 12;

// Venus registers (Linux hfi_venus_io.h: CPU_CS at 0xd2000, CPU_IC at 0xdf000, the wrapper at 0xe0000)
const VIDC_CTRL_INIT: u32 = 0xd2048;
const SCIACMDARG0: u32 = 0xd204c; // the firmware's control status
const SCIACMDARG1: u32 = 0xd2050; // queue table info
const SCIACMDARG2: u32 = 0xd2054; // queue table address
const SFR_ADDR: u32 = 0xd205c;
const UC_REGION_ADDR: u32 = 0xd2064;
const UC_REGION_SIZE: u32 = 0xd2068;
const CPU_IC_SOFTINT: u32 = 0xdf018;
const WRAPPER_INTR_MASK: u32 = 0xe0010;
const INTR_MASK_A2HVCODEC: u32 = 1 << 3; // only the CPU's (A2H) and the watchdog's interrupts
const INTR_A2H: i32 = 1 << 2;
const INTR_WATCHDOG: i32 = 1 << 4;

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

fn reg_read(offset: u32) -> Result<u32, i32> {
    // SAFETY: op 11 writes the value back into the Io it was given; no buffer.
    let (r, io) = unsafe {
        hal_io(
            VENUS,
            Io {
                a: OP_READ,
                b: offset,
                ..Io::default()
            },
        )
    };
    if r < 0 { Err(r) } else { Ok(io.len) }
}

fn reg_write(offset: u32, value: u32) -> Result<(), i32> {
    // SAFETY: op 12 takes only numbers.
    let (r, _) = unsafe {
        hal_io(
            VENUS,
            Io {
                a: OP_WRITE,
                b: offset,
                len: value,
                buf: 0,
            },
        )
    };
    if r < 0 { Err(r) } else { Ok(()) }
}

/// An op on a buffer or a register: `{op | seg << 8, offset, len}`, no data.
pub(crate) fn venus_io(op: u32, offset: u32, len: u32) -> i32 {
    // SAFETY: ops 5, 7, 8 and 13 take only numbers.
    unsafe {
        hal_io(
            VENUS,
            Io {
                a: op,
                b: offset,
                len,
                buf: 0,
            },
        )
    }
    .0
}

/// op 6: a buffer in Venus's window, `{handle, iova, size}` in the Io.
pub(crate) fn venus_alloc(size: u32, cached: bool) -> (i32, Io) {
    // SAFETY: op 6 writes {handle, iova, size} back into the Io; no buffer.
    unsafe {
        hal_io(
            VENUS,
            Io {
                a: OP_ALLOC | (cached as u32) << 8,
                len: size,
                ..Io::default()
            },
        )
    }
}

/// The HFI memory: an uncached chunk shared with Venus, read and written word by word.
pub(crate) struct Shared {
    base: *mut u32,
}

impl Mem for Shared {
    fn rd(&self, word: usize) -> u32 {
        // SAFETY: `word` is inside the chunk (the hfi crate's layout fits hfi::UC_REGION_SIZE, the size allocated).
        unsafe { self.base.add(word).read_volatile() }
    }
    fn wr(&mut self, word: usize, value: u32) {
        // SAFETY: as rd.
        unsafe { self.base.add(word).write_volatile(value) }
    }
    fn barrier(&self) {
        // SAFETY: a barrier only. Uncached memory and Venus's register writes: dsb, not dmb.
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) }
    }
}

/// Wait up to `ms` for Venus's interrupt: the wrapper's status bits, or KErrTimedOut.
pub(crate) fn wait_irq(ms: u64) -> i32 {
    let status = TRequestStatus::pending();
    let s = (&status as *const TRequestStatus).cast_mut().cast();
    // SAFETY: the kernel keeps `s` until it completes it or op 10 cancels it, both before `status` goes away.
    let mut io = Io {
        a: OP_WAIT,
        ..Io::default()
    };
    let r = unsafe { sys::hal(VENUS, (&mut io as *mut Io).cast(), s) };
    if r < 0 {
        return r;
    }
    let t0 = time::millis();
    while status.is_pending() && time::millis() - t0 < ms {
        time::sleep(1000);
    }
    if status.is_pending() {
        // SAFETY: op 10 only completes our own request.
        io.a = OP_CANCEL;
        unsafe { sys::hal(VENUS, (&mut io as *mut Io).cast(), s) };
        wait_for_request(&status);
        return KERR_TIMED_OUT;
    }
    wait_for_request(&status)
}

pub(crate) fn send(m: &mut Shared, pkt: &[u32]) -> Result<(), i32> {
    match hfi::write(m, Queue::Cmd, pkt) {
        Ok(true) => reg_write(CPU_IC_SOFTINT, 1 << 15), // the H2A doorbell
        Ok(false) => Ok(()),
        Err(e) => {
            dprintln!("[venusd] cmd queue: {:?}", e);
            Err(-20)
        }
    }
}

fn log_text(what: &str, words: &[u32]) {
    let mut b = [0u8; 120];
    let t = hfi::text(words, &mut b);
    dprintln!(
        "[venusd] {}: {}",
        what,
        core::str::from_utf8(t).unwrap_or("(not text)").trim() // its messages start with a newline
    );
}

/// Drain the debug queue into the log.
pub(crate) fn debug_log(m: &mut Shared, pkt: &mut [u32]) {
    while let Ok(n) = hfi::read(m, Queue::Debug, pkt) {
        if let Some(Msg::Debug { data, .. }) = hfi::parse(&pkt[..n]) {
            log_text("fw", data);
        }
    }
}

/// The VN4 gate: the queues to the firmware, its control loop started, SYS_INIT done and its version string.
fn hfi_boot() -> Result<port::Venus, i32> {
    let (r, io) = venus_alloc(hfi::UC_REGION_SIZE, false);
    if r < 0 {
        dprintln!("[venusd] queue memory: alloc failed ({})", r);
        return Err(r);
    }
    let (chunk, iova) = (Chunk::from_handle(io.a as i32), io.b);
    let mut m = Shared {
        base: chunk.base().cast(),
    };
    hfi::init(&mut m, iova);
    dprintln!(
        "[venusd] queues at iova {:#010x} ({} KB), sfr at +{:#x}",
        iova,
        io.len >> 10,
        hfi::SFR_OFFSET
    );
    // Linux venus_run + venus_boot_core (no register presets on sdm845 v2)
    reg_write(UC_REGION_ADDR, iova)?;
    reg_write(UC_REGION_SIZE, hfi::UC_REGION_SIZE)?;
    reg_write(SCIACMDARG2, iova)?;
    reg_write(SCIACMDARG1, 1)?;
    reg_write(SFR_ADDR, iova + hfi::SFR_OFFSET)?;
    reg_write(WRAPPER_INTR_MASK, INTR_MASK_A2HVCODEC)?;
    reg_write(VIDC_CTRL_INIT, 1)?;
    let t0 = time::millis();
    let mut ctrl = 0;
    for _ in 0..200 {
        ctrl = reg_read(SCIACMDARG0)?;
        if ctrl != 0 {
            break;
        }
        time::sleep(1000);
    }
    dprintln!(
        "[venusd] ctrl init: status {:#010x} after {} ms",
        ctrl,
        time::millis() - t0
    );
    if ctrl & 0xfe == 4 {
        dprintln!("[venusd] the firmware refused UC_REGION");
        return Err(-20);
    }
    if ctrl == 0 {
        return Err(KERR_TIMED_OUT);
    }

    // Linux venus_core_init: SYS_INIT, the image version, the debug log level
    send(&mut m, &cmd::sys_init())?;
    send(&mut m, &cmd::sys_get_property(id::PROP_SYS_IMAGE_VERSION))?;
    send(
        &mut m,
        &cmd::sys_debug_config(id::DEBUG_MSG_ERROR | id::DEBUG_MSG_FATAL),
    )?;
    // Linux venus_sys_set_default_properties: the firmware powers vcodec0 itself (its GDSC is in HW control, kernel
    // VcodecPower); without this it never powers it on and a session's first frame stalls in ResetCore
    send(&mut m, &cmd::sys_power_control(true))?;
    let mut pkt = vec![0u32; hfi::MAX_PACKET_WORDS];
    let (mut init, mut version, mut irqs, mut a2h) = (false, false, 0, 0);
    let t0 = time::millis();
    while !(init && version) && time::millis() - t0 < 3000 {
        let bits = wait_irq(500);
        if bits > 0 {
            irqs += 1;
            a2h += (bits & INTR_A2H != 0) as u32;
        }
        if bits > 0 && bits & INTR_WATCHDOG != 0 {
            dprintln!("[venusd] watchdog interrupt ({:#x})", bits);
        }
        debug_log(&mut m, &mut pkt);
        while let Ok(n) = hfi::read(&mut m, Queue::Msg, &mut pkt) {
            match hfi::parse(&pkt[..n]) {
                Some(Msg::SysInit {
                    error, properties, ..
                }) => {
                    init = true;
                    dprintln!(
                        "[venusd] SYS_INIT done: error {:#x}, {} properties, {} ms",
                        error,
                        properties,
                        time::millis() - t0
                    );
                }
                Some(Msg::PropertyInfo {
                    property: id::PROP_SYS_IMAGE_VERSION,
                    data,
                }) => {
                    version = true;
                    log_text("firmware", data);
                }
                Some(Msg::Event {
                    event,
                    data1,
                    data2,
                    ..
                }) => dprintln!("[venusd] event {:#x} ({:#x} {:#x})", event, data1, data2),
                _ => dprintln!("[venusd] message {:#x} ({} words)", pkt[1], n),
            }
        }
    }
    let ctrl = reg_read(SCIACMDARG0).unwrap_or(0);
    dprintln!(
        "[venusd] hfi: init {} version {}; {} interrupts (a2h {}), ctrl status {:#010x}",
        init,
        version,
        irqs,
        a2h,
        ctrl
    );
    let mut b = [0u8; 120];
    let sfr = hfi::sfr(&m, &mut b);
    if !sfr.is_empty() {
        dprintln!(
            "[venusd] sfr: {}",
            core::str::from_utf8(sfr).unwrap_or("(not text)")
        );
    }
    if init {
        Ok(port::Venus::new(m, chunk))
    } else {
        Err(KERR_TIMED_OUT)
    }
}

/// This thread's CPU time in µs (ThreadGetCpuTime), 0 if the kernel doesn't count it.
pub(crate) fn cpu_us() -> i64 {
    let mut t = 0i64;
    // SAFETY: ThreadGetCpuTime(KCurrentThreadHandle, TInt64&) writes the 8 bytes of `t`.
    let r = unsafe {
        e32::sys::swi::exec4::<{ e32::sys::execs::slow::THREAD_GET_CPU_TIME }>(
            0xffff_8001,
            &mut t as *mut i64 as u32,
            0,
            0,
        )
    };
    if r as i32 == 0 { t } else { 0 }
}

/// What fshell gave after the name (UTF-16 in the kernel's copy), as ASCII.
fn command_line() -> alloc::string::String {
    let mut b = vec![0u8; 512];
    let mut des = e32::sys::TPtr8::new(&mut b);
    // SAFETY: ProcessCommandLine(KCurrentProcessHandle, TDes8&) writes at most the descriptor's 512 bytes into `b`.
    unsafe {
        e32::sys::swi::exec4::<{ e32::sys::execs::slow::PROCESS_COMMAND_LINE }>(
            0xffff_8000,
            &mut des as *mut _ as u32,
            0,
            0,
        )
    };
    let n = des.len().min(b.len());
    b[..n].chunks(2).map(|c| c[0] as char).collect()
}

/// Load the firmware and start HFI: Venus ready for sessions.
fn boot() -> Result<port::Venus, i32> {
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
            return Err(e);
        }
    }
    log_state("running");
    match hfi_boot() {
        Ok(v) => {
            // vcodec0 runs the sessions (VIDEOCORES_USAGE 1); the firmware power-collapses it between frames
            dprintln!("[venusd] vcodec0 on -> {}", venus(5, 0, 1, &[]));
            Ok(v)
        }
        Err(e) => {
            log_state("hfi failed");
            Err(e)
        }
    }
}

fn main() -> i32 {
    let line = command_line();
    let mut args = line.split_whitespace();
    let first = args.next();
    if first == Some("--test-client") {
        // a NeoVideo client in this process: it doesn't boot Venus (the serving VENUSD does)
        let path = args.next().unwrap_or("C:\\venus.h264");
        let mut num = || args.next().and_then(|n| n.parse().ok());
        let (frames, fps, hold) = (num().unwrap_or(300), num().unwrap_or(0), num().unwrap_or(2));
        return client::run(path, frames, fps, hold as usize);
    }
    let test = first == Some("--test-decode");
    // started by a client (browser, Files) on demand, often two at once (a page with two players): the name is taken
    // before the boot, so a second VENUSD exits instead of resetting Venus under the first. A client connecting during
    // the boot waits for the loop.
    let server = if test {
        None
    } else {
        match serve::claim() {
            Some(s) => Some(s),
            None => return 0,
        }
    };
    let mut v = match boot() {
        Ok(v) => v,
        Err(e) => return e,
    };
    if test {
        let path = args.next().unwrap_or("C:\\venus.h264");
        let frames = args.next().and_then(|n| n.parse().ok()).unwrap_or(300);
        return test::run(&mut v, path, frames);
    }
    serve::run(server.unwrap(), v)
}

e32::main!(main);
