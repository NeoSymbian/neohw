// SPDX-License-Identifier: Apache-2.0
//! GPUINIT.EXE (docs hardware/gpu.md "Firmware", GX4): a one-shot that reads vendor_a's `firmware/a630_sqe.fw`,
//! `a630_gmu.bin` and the zap (`a615_zap.mdt` + its loadable `.bNN`) through ext4ro, streams each into the NeoGpu
//! driver's LOAD_FIRMWARE, starts the GPU and logs what it is. On any error it logs the step and the error code and
//! exits with that code. Firmware never leaves the phone.
#![no_std]
extern crate alloc;

use alloc::format;
use alloc::vec::Vec;
use e32::gpu::Gpu;
use e32::sys::gpu::{fw, param};
use e32::{dprintln, time};
use sys::mdt::{loadable, phdrs};
use sys::{Vendor, ext4_err};

type Fs = ext4ro::Fs<Vendor>;

const KERR_CORRUPT: i32 = -20;
const KERR_IN_USE: i32 = -14;
/// How long `start` is tried again while TrustZone refuses the zap beside another load (from GPUINIT's start).
const START_MS: u64 = 60_000;

/// `r`, with its error logged against `what`.
fn step<T>(what: &str, r: Result<T, i32>) -> Result<T, i32> {
    r.inspect_err(|e| dprintln!("[gpuinit] {} failed ({})", what, e))
}

fn read(fs: &mut Fs, name: &str) -> Result<Vec<u8>, i32> {
    let f = fs.find(&format!("firmware/{name}")).map_err(ext4_err)?;
    fs.read(&f).map_err(ext4_err)
}

/// One whole file as image `kind`: its size.
fn image(gpu: &Gpu, fs: &mut Fs, kind: u32, name: &str) -> Result<usize, i32> {
    let data = step(name, read(fs, name))?;
    step(
        name,
        gpu.load_firmware(kind, 0, data.len() as u32, 0, &data),
    )?;
    Ok(data.len())
}

/// The zap: the .mdt, then each loadable segment by its program header index (as VENUSD streams Venus).
fn zap(gpu: &Gpu, fs: &mut Fs) -> Result<usize, i32> {
    let mdt = step("a615_zap.mdt", read(fs, "a615_zap.mdt"))?;
    let ph = step("a615_zap.mdt headers", phdrs(&mdt).ok_or(KERR_CORRUPT))?;
    step(
        "a615_zap.mdt",
        gpu.load_firmware(fw::ZAP_MDT, 0, mdt.len() as u32, 0, &mdt),
    )?;
    let mut bytes = mdt.len();
    for (i, p) in ph.iter().enumerate().filter(|(_, p)| loadable(p)) {
        let name = format!("a615_zap.b{i:02}");
        let data = step(&name, read(fs, &name))?;
        let seg = step(&name, data.get(..p.1 as usize).ok_or(KERR_CORRUPT))?;
        step(
            &name,
            gpu.load_firmware(fw::ZAP_SEGMENT, i as u32, p.1, 0, seg),
        )?;
        bytes += seg.len();
    }
    Ok(bytes)
}

fn run() -> Result<(), i32> {
    let t0 = time::millis(); // since boot (the kernel's tick count)
    dprintln!("[gpuinit] starts at boot +{} ms", t0);
    let gpu = step("open NeoGpu", Gpu::open())?;
    let mut fs = step("vendor_a", Fs::open(Vendor).map_err(ext4_err))?;
    let sqe = image(&gpu, &mut fs, fw::SQE, "a630_sqe.fw")?;
    let gmu = image(&gpu, &mut fs, fw::GMU, "a630_gmu.bin")?;
    let zap = zap(&gpu, &mut fs)?;
    // the zap loads beside HWHUB's ADSP load (17 MB); should TrustZone refuse it there for longer than the kernel's
    // 10 s, try again until the ADSP is in
    let mut r = gpu.start();
    while r == Err(KERR_IN_USE) && time::millis() - t0 < START_MS {
        dprintln!("[gpuinit] start: the firmware loader is busy, again in 500 ms");
        time::sleep(500_000);
        r = gpu.start();
    }
    step("start", r)?;
    let ms = time::millis() - t0;
    let gpu_id = step("GPU_ID", gpu.param(param::GPU_ID))?;
    let chip = step("CHIP_ID", gpu.param(param::CHIP_ID))?;
    let hz = step("MAX_FREQ", gpu.param(param::MAX_FREQ))?;
    dprintln!(
        "[gpuinit] A{} chip {:08x}, {} MHz max, firmware {}+{}+{} bytes in {} ms; cp running at boot +{} ms",
        gpu_id,
        chip,
        hz / 1_000_000,
        sqe,
        gmu,
        zap,
        ms,
        t0 + ms
    );
    Ok(())
}

fn main() -> i32 {
    match run() {
        Ok(()) => 0,
        Err(e) => e,
    }
}

e32::main!(main);
