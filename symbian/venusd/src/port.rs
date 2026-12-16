// SPDX-License-Identifier: Apache-2.0
//! VN5: Venus as the decode session's [`Port`]: the HFI queues (the shared memory VN4 set up), the doorbell, and the
//! buffers in Venus's SMMU window (HAL 0x4e2c ops 6-8), each a shared chunk mapped into this process.

use crate::{Shared, venus_io};
use alloc::vec::Vec;
use e32::chunk::Chunk;
use e32::dprintln;
use hfi::vdec::{Buf, Memory, Port};
use hfi::{Msg, Queue};

const OP_FREE: u32 = 7;
const OP_SYNC: u32 = 8;
const OP_PERF: u32 = 13;
/// op 8's direction: Venus wrote, the CPU reads
pub const SYNC_FOR_CPU: u32 = 2;

pub struct Venus {
    pub mem: Shared,
    /// the HFI queues' chunk: unmapped when the handle closes
    pub _queues: Chunk,
    bufs: Vec<(u32, Chunk)>,
    /// a message packet (MAX_PACKET_WORDS), not on the stack
    pkt: Vec<u32>,
}

impl Venus {
    pub fn new(mem: Shared, queues: Chunk) -> Self {
        Venus {
            mem,
            _queues: queues,
            bufs: Vec::new(),
            pkt: alloc::vec![0; hfi::MAX_PACKET_WORDS],
        }
    }

    /// Make `len` bytes at `iova` of a cached buffer current for the CPU (after Venus wrote them).
    pub fn sync(&self, iova: u32, len: u32, dir: u32) {
        let r = venus_io(OP_SYNC | dir << 8, iova, len);
        if r < 0 {
            dprintln!("[venusd] sync {:#x}+{:#x} failed ({})", iova, len, r);
        }
    }

    /// Read every waiting message: the firmware's log lines are logged, the rest go to `f`.
    pub fn pump(&mut self, mut f: impl FnMut(&mut Self, &Msg)) {
        let mut pkt = core::mem::take(&mut self.pkt);
        crate::debug_log(&mut self.mem, &mut pkt);
        loop {
            match hfi::read(&mut self.mem, Queue::Msg, &mut pkt) {
                Ok(n) => match hfi::parse(&pkt[..n]) {
                    Some(m) => {
                        if let Msg::Event {
                            session,
                            event,
                            data1,
                            data2,
                            ..
                        } = m
                            && event != hfi::id::EVENT_RELEASE_BUFFER_REFERENCE
                        {
                            dprintln!(
                                "[venusd] event {:#x} session {:#x} ({:#x} {:#x})",
                                event,
                                session,
                                data1,
                                data2
                            );
                        }
                        f(self, &m)
                    }
                    None => dprintln!("[venusd] short message {:#x} ({} words)", pkt[1], n),
                },
                Err(hfi::Error::Empty) => break,
                Err(e) => {
                    dprintln!("[venusd] msg queue: {:?}", e);
                    break;
                }
            }
        }
        self.pkt = pkt;
    }
}

/// HAL op 13: 1 = Venus at 100 MHz with the 1080p30 decode bandwidth (WB10h), 0 = back to 19.2 MHz. A failure
/// leaves it at 19.2 MHz: decoding still works, slower.
pub fn perf(level: u32) {
    let mhz = if level == 1 { "100" } else { "19.2" };
    match venus_io(OP_PERF, level, 0) {
        r if r < 0 => dprintln!("[venusd] clock {} MHz failed ({})", mhz, r),
        _ => dprintln!("[venusd] clock {} MHz", mhz),
    }
}

impl Port for Venus {
    fn send(&mut self, pkt: &[u32]) -> Result<(), i32> {
        crate::send(&mut self.mem, pkt)
    }

    fn alloc(&mut self, size: u32, mem: Memory) -> Result<Buf, i32> {
        // Venus-only and bitstream memory uncached (written once, never read back); pictures cached for reading
        let cached = mem == Memory::Output;
        let (r, io) = crate::venus_alloc(size, cached);
        if r < 0 {
            dprintln!(
                "[venusd] alloc {} KB ({:?}) failed ({})",
                size >> 10,
                mem,
                r
            );
            return Err(r);
        }
        let chunk = Chunk::from_handle(io.a as i32);
        let buf = Buf {
            iova: io.b,
            size: io.len,
            handle: io.a as i32,
            base: chunk.base() as usize,
        };
        self.bufs.push((buf.iova, chunk));
        Ok(buf)
    }

    fn free(&mut self, buf: Buf) {
        let _ = venus_io(OP_FREE, buf.iova, 0);
        // the handle closes with the chunk: the pages go
        self.bufs.retain(|(iova, _)| *iova != buf.iova);
    }
}
