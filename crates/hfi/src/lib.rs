// SPDX-License-Identifier: Apache-2.0
//! Venus HFI 4xx, the host side (docs hardware/venus.md VN4): the shared memory the host gives the firmware (a queue
//! table, three rings and the SFR), ring reads and writes, and the packets. No I/O: VENUSD maps the memory (an
//! uncached buffer from HAL 0x4e2c) and implements [`Mem`] over it with volatile accesses and barriers.
//!
//! Facts (the layout, the queue defaults, the ring rules, packet numbers and layouts) from Linux
//! `drivers/media/platform/qcom/venus/{hfi_venus.c,hfi_cmds.h,hfi_msgs.h,hfi_helper.h}`; the code is ours.
//!
//! The layout, from the start of the shared buffer (its IOVA goes to `UC_REGION_ADDR` and `CPU_CS_SCIACMDARG2`):
//! - the queue table: a 24-byte header, then three 56-byte queue headers (cmd host->Venus, msg and debug Venus->host);
//! - the three rings, [`QUEUE_BYTES`] each, right after the table;
//! - the SFR ("subsystem failure reason", the firmware's crash text) at [`SFR_OFFSET`], 4 KB.
//!
//! [`UC_REGION_SIZE`] (Linux `SHARED_QSIZE`, 3 MB) covers all of it.

#![cfg_attr(not(test), no_std)]

/// One ring: 1024-byte packets x 50 buffers x 16 clients (Linux IFACEQ_QUEUE_SIZE).
pub const QUEUE_BYTES: u32 = 1024 * 50 * 16;
const TABLE_HDR_BYTES: u32 = 24;
const QHDR_BYTES: u32 = 56;
const QUEUES: u32 = 3;
const TABLE_BYTES: u32 = TABLE_HDR_BYTES + QHDR_BYTES * QUEUES;
const fn align(v: u32, a: u32) -> u32 {
    (v + a - 1) & !(a - 1)
}
/// Where the SFR starts: after the table and the rings, 4 KB aligned.
pub const SFR_OFFSET: u32 = align(TABLE_BYTES + QUEUE_BYTES * QUEUES, 4096);
pub const SFR_BYTES: u32 = 4096;
/// The uncached region the firmware is told about (Linux SHARED_QSIZE: SFR + queues + QDSS, 1 MB aligned) and the
/// size of the buffer to allocate.
pub const UC_REGION_SIZE: u32 = align(SFR_BYTES + (SFR_OFFSET) + 4096, 0x10_0000);

/// The queues, in table order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Queue {
    /// host -> Venus
    Cmd = 0,
    /// Venus -> host: replies and events
    Msg = 1,
    /// Venus -> host: the firmware's log
    Debug = 2,
}

/// The shared memory as 32-bit words from its start (offset / 4).
pub trait Mem {
    fn rd(&self, word: usize) -> u32;
    fn wr(&mut self, word: usize, value: u32);
    /// Order what was written before against what comes after, as seen by Venus (a `dsb` on the phone).
    fn barrier(&self) {}
}

impl Mem for [u32] {
    fn rd(&self, word: usize) -> u32 {
        self[word]
    }
    fn wr(&mut self, word: usize, value: u32) {
        self[word] = value;
    }
}

// a queue header's fields, in words
const Q_STATUS: usize = 0;
const Q_START: usize = 1;
const Q_TYPE: usize = 2;
const Q_SIZE: usize = 3;
const Q_RX_WM: usize = 6;
const Q_TX_WM: usize = 7;
const Q_RX_REQ: usize = 8;
const Q_TX_REQ: usize = 9;
const Q_READ: usize = 12;
const Q_WRITE: usize = 13;

fn qhdr(q: Queue) -> usize {
    ((TABLE_HDR_BYTES + QHDR_BYTES * q as u32) / 4) as usize
}
fn ring(q: Queue) -> usize {
    ((TABLE_BYTES + QUEUE_BYTES * q as u32) / 4) as usize
}
const RING_WORDS: u32 = QUEUE_BYTES / 4;
/// The largest packet [`read`] takes (Linux IFACEQ_VAR_HUGE_PKT_SIZE).
pub const MAX_PACKET_WORDS: usize = 12 * 1024 / 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Nothing to read.
    Empty,
    /// No room for the packet (Venus is asked for an interrupt once there is).
    Full,
    /// A header or index out of range, or a packet's size field doesn't match: the ring is dropped up to the writer.
    Bad,
    /// The output is smaller than the packet waiting.
    TooSmall,
}

/// Lay out the table, the queue headers (Linux venus_set_qhdr_defaults) and the SFR, for a buffer at `iova`.
pub fn init<M: Mem + ?Sized>(m: &mut M, iova: u32) {
    for w in 0..(TABLE_BYTES / 4) as usize {
        m.wr(w, 0);
    }
    m.wr(0, 0); // version
    m.wr(1, TABLE_BYTES);
    m.wr(2, TABLE_HDR_BYTES); // qhdr0_offset
    m.wr(3, QHDR_BYTES);
    m.wr(4, QUEUES); // num_q
    m.wr(5, QUEUES); // num_active_q
    for q in [Queue::Cmd, Queue::Msg, Queue::Debug] {
        let h = qhdr(q);
        m.wr(h + Q_STATUS, 1);
        m.wr(h + Q_START, iova + (ring(q) * 4) as u32);
        m.wr(h + Q_TYPE, 0x0101_0000 | q as u32);
        m.wr(h + Q_SIZE, RING_WORDS);
        m.wr(h + Q_RX_WM, 1);
        m.wr(h + Q_TX_WM, 1);
        // the debug queue never asks for interrupts (Linux: it is drained on every other one)
        m.wr(h + Q_RX_REQ, (q != Queue::Debug) as u32);
    }
    m.wr((SFR_OFFSET / 4) as usize, SFR_BYTES); // hfi_sfr.buf_size
    m.wr((SFR_OFFSET / 4) as usize + 1, 0);
    m.barrier();
}

/// Put one packet (its first word is its size in bytes) on the cmd queue. `Ok(true)`: Venus asked to be told
/// (rx_req): ring the doorbell (`CPU_IC_SOFTINT`).
pub fn write<M: Mem + ?Sized>(m: &mut M, q: Queue, pkt: &[u32]) -> Result<bool, Error> {
    let h = qhdr(q);
    let words = pkt.len() as u32;
    if words == 0 || pkt[0] != words * 4 {
        return Err(Error::Bad);
    }
    let (rd, wr, size) = (m.rd(h + Q_READ), m.rd(h + Q_WRITE), m.rd(h + Q_SIZE));
    if size != RING_WORDS || rd >= size || wr >= size {
        return Err(Error::Bad);
    }
    let free = if wr >= rd { size - (wr - rd) } else { rd - wr };
    if free <= words {
        m.wr(h + Q_TX_REQ, 1);
        m.barrier();
        return Err(Error::Full);
    }
    m.wr(h + Q_TX_REQ, 0);
    let base = ring(q);
    for (i, &w) in pkt.iter().enumerate() {
        m.wr(base + ((wr + i as u32) % size) as usize, w);
    }
    m.barrier(); // the packet before the index
    m.wr(h + Q_WRITE, (wr + words) % size);
    let rx_req = m.rd(h + Q_RX_REQ) != 0;
    m.barrier(); // the index before the doorbell
    Ok(rx_req)
}

/// Take the next packet from the msg or debug queue into `out`; its length in words. With the queue empty, asks
/// Venus for an interrupt on the next message (msg queue only) and returns [`Error::Empty`].
pub fn read<M: Mem + ?Sized>(m: &mut M, q: Queue, out: &mut [u32]) -> Result<usize, Error> {
    let h = qhdr(q);
    let (rd, wr, size) = (m.rd(h + Q_READ), m.rd(h + Q_WRITE), m.rd(h + Q_SIZE));
    let want_irq = (q == Queue::Msg) as u32;
    if size != RING_WORDS || rd >= size || wr >= size {
        return Err(Error::Bad);
    }
    if rd == wr {
        m.wr(h + Q_RX_REQ, want_irq);
        m.barrier();
        return Err(Error::Empty);
    }
    let base = ring(q);
    let bytes = m.rd(base + rd as usize);
    let words = bytes / 4;
    if words == 0 || bytes % 4 != 0 || words as usize > MAX_PACKET_WORDS {
        m.wr(h + Q_READ, wr); // drop everything up to the writer, as Linux does
        m.barrier();
        return Err(Error::Bad);
    }
    if words as usize > out.len() {
        return Err(Error::TooSmall);
    }
    for (i, o) in out.iter_mut().take(words as usize).enumerate() {
        *o = m.rd(base + ((rd + i as u32) % size) as usize);
    }
    m.barrier(); // the packet before the index
    let next = (rd + words) % size;
    m.wr(h + Q_READ, next);
    m.wr(h + Q_RX_REQ, if next == wr { want_irq } else { 0 });
    m.barrier();
    Ok(words as usize)
}

/// The SFR's text (the firmware's last words after a crash), up to its first NUL, into `buf`.
pub fn sfr<'b, M: Mem + ?Sized>(m: &M, buf: &'b mut [u8]) -> &'b [u8] {
    let w0 = (SFR_OFFSET / 4) as usize + 1;
    let mut n = 0;
    'words: for i in 0..(SFR_BYTES / 4 - 1) as usize {
        for b in m.rd(w0 + i).to_le_bytes() {
            if b == 0 || n == buf.len() {
                break 'words;
            }
            buf[n] = b;
            n += 1;
        }
    }
    &buf[..n]
}

/// Packet types and property ids (hfi_cmds.h, hfi_msgs.h, hfi_helper.h).
pub mod id {
    pub const CMD_SYS_INIT: u32 = 0x10001;
    pub const CMD_SYS_SET_PROPERTY: u32 = 0x10005;
    pub const CMD_SYS_GET_PROPERTY: u32 = 0x10006;
    pub const CMD_SYS_SESSION_INIT: u32 = 0x10007;
    pub const CMD_SYS_SESSION_END: u32 = 0x10008;
    pub const CMD_SESSION_SET_PROPERTY: u32 = 0x11001;
    pub const CMD_SESSION_SET_BUFFERS: u32 = 0x11002;
    pub const CMD_SESSION_LOAD_RESOURCES: u32 = 0x211001;
    pub const CMD_SESSION_START: u32 = 0x211002;
    pub const CMD_SESSION_STOP: u32 = 0x211003;
    pub const CMD_SESSION_EMPTY_BUFFER: u32 = 0x211004;
    pub const CMD_SESSION_FILL_BUFFER: u32 = 0x211005;
    pub const CMD_SESSION_FLUSH: u32 = 0x211008;
    pub const CMD_SESSION_RELEASE_BUFFERS: u32 = 0x21100b;
    pub const CMD_SESSION_RELEASE_RESOURCES: u32 = 0x21100c;

    pub const MSG_SYS_INIT: u32 = 0x20001;
    pub const MSG_SYS_DEBUG: u32 = 0x20004;
    pub const MSG_SYS_SESSION_INIT: u32 = 0x20006;
    pub const MSG_SYS_SESSION_END: u32 = 0x20007;
    pub const MSG_SYS_COV: u32 = 0x20009;
    pub const MSG_SYS_PROPERTY_INFO: u32 = 0x2000a;
    pub const MSG_EVENT_NOTIFY: u32 = 0x21001;
    pub const MSG_SESSION_LOAD_RESOURCES: u32 = 0x221001;
    pub const MSG_SESSION_START: u32 = 0x221002;
    pub const MSG_SESSION_STOP: u32 = 0x221003;
    pub const MSG_SESSION_EMPTY_BUFFER: u32 = 0x221007;
    pub const MSG_SESSION_FILL_BUFFER: u32 = 0x221008;

    pub const ARCH_OX: u32 = 1; // HFI_VIDEO_ARCH_OX
    pub const PROP_SYS_DEBUG_CONFIG: u32 = 0x1;
    pub const PROP_SYS_CODEC_POWER_PLANE_CTRL: u32 = 0x5;
    pub const PROP_SYS_IMAGE_VERSION: u32 = 0x6;
    pub const DEBUG_MSG_ERROR: u32 = 0x08;
    pub const DEBUG_MSG_FATAL: u32 = 0x10;
    pub const DEBUG_MODE_QUEUE: u32 = 0x01;

    pub const SESSION_TYPE_DEC: u32 = 2; // VIDC_SESSION_TYPE_DEC
    pub const CODEC_H264: u32 = 0x2;
    pub const CODEC_HEVC: u32 = 0x2000;
    pub const CODEC_VP9: u32 = 0x4000;
    pub const BUFFER_INPUT: u32 = 1;
    pub const BUFFER_OUTPUT: u32 = 2;
    pub const BUFFER_OUTPUT2: u32 = 3;
    pub const EVENT_SYS_ERROR: u32 = 1;
}

/// Command packets, ready for [`write`] (their first word is their size in bytes).
pub mod cmd {
    use super::id::*;

    pub fn sys_init() -> [u32; 3] {
        [12, CMD_SYS_INIT, ARCH_OX]
    }
    pub fn sys_get_property(property: u32) -> [u32; 4] {
        [16, CMD_SYS_GET_PROPERTY, 1, property]
    }
    /// The firmware's log into the debug queue (`config`: DEBUG_MSG_* levels).
    pub fn sys_debug_config(config: u32) -> [u32; 6] {
        [
            24,
            CMD_SYS_SET_PROPERTY,
            1,
            PROP_SYS_DEBUG_CONFIG,
            config,
            DEBUG_MODE_QUEUE,
        ]
    }
    /// Let the firmware power-collapse the codec between frames.
    pub fn sys_power_control(enable: bool) -> [u32; 5] {
        [
            20,
            CMD_SYS_SET_PROPERTY,
            1,
            PROP_SYS_CODEC_POWER_PLANE_CTRL,
            enable as u32,
        ]
    }
    pub fn session_init(session: u32, domain: u32, codec: u32) -> [u32; 5] {
        [20, CMD_SYS_SESSION_INIT, session, domain, codec]
    }
    /// A packet that is only its type and session: end, load/release resources, start, stop.
    pub fn session(kind: u32, session: u32) -> [u32; 3] {
        [12, kind, session]
    }
    /// One buffer handed to the firmware. Output buffers carry an extradata address beside each buffer.
    pub fn session_set_buffers(
        session: u32,
        kind: u32,
        size: u32,
        extradata_size: u32,
        addr: u32,
        extradata: u32,
    ) -> ([u32; 10], usize) {
        let output = kind == BUFFER_OUTPUT || kind == BUFFER_OUTPUT2;
        let words = if output { 10 } else { 9 };
        let ex = if output { extradata_size } else { 0 };
        let p = [
            words as u32 * 4,
            CMD_SESSION_SET_BUFFERS,
            session,
            kind,
            size,
            ex,
            size, // min_buffer_size
            1,    // num_buffers
            addr,
            extradata,
        ];
        (p, words)
    }
    /// A compressed (bitstream) input buffer, for decoding.
    pub fn session_empty_buffer(
        session: u32,
        timestamp: u64,
        flags: u32,
        addr: u32,
        alloc_len: u32,
        filled_len: u32,
        tag: u32,
    ) -> [u32; 15] {
        [
            60,
            CMD_SESSION_EMPTY_BUFFER,
            session,
            (timestamp >> 32) as u32,
            timestamp as u32,
            flags,
            0, // mark_target
            0, // mark_data
            0, // offset
            alloc_len,
            filled_len,
            tag,
            addr,
            0, // extradata_buffer
            0,
        ]
    }
    /// An output (picture) buffer to fill; `stream` 0 = OUTPUT, 1 = OUTPUT2.
    pub fn session_fill_buffer(
        session: u32,
        stream: u32,
        addr: u32,
        alloc_len: u32,
        tag: u32,
        extradata: u32,
    ) -> [u32; 11] {
        [
            44,
            CMD_SESSION_FILL_BUFFER,
            session,
            stream,
            0,
            alloc_len,
            0,
            tag,
            addr,
            extradata,
            0,
        ]
    }
}

/// A message from the msg or debug queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Msg<'a> {
    /// SYS_INIT's reply: its error and how many properties follow (the codecs and their capabilities).
    SysInit {
        error: u32,
        properties: u32,
        data: &'a [u32],
    },
    /// A system property's value (IMAGE_VERSION: a NUL-terminated string, read with [`text`]).
    PropertyInfo {
        property: u32,
        data: &'a [u32],
    },
    /// A line of the firmware's log (its text: [`text`]).
    Debug {
        level: u32,
        data: &'a [u32],
    },
    /// An event (EVENT_SYS_ERROR: the firmware failed).
    Event {
        session: u32,
        event: u32,
        data1: u32,
        data2: u32,
    },
    SessionInit {
        session: u32,
        error: u32,
    },
    /// A reply that is only a session and an error: end, load resources, start, stop, ...
    SessionDone {
        kind: u32,
        session: u32,
        error: u32,
    },
    EmptyBufferDone {
        session: u32,
        error: u32,
        filled_len: u32,
        tag: u32,
        addr: u32,
    },
    FillBufferDone {
        session: u32,
        error: u32,
        flags: u32,
        timestamp: u64,
        filled_len: u32,
        offset: u32,
        width: u32,
        height: u32,
        tag: u32,
        addr: u32,
    },
    Other {
        kind: u32,
    },
}

/// Read a packet `read` returned. `None` if it is shorter than its type's layout.
pub fn parse(p: &[u32]) -> Option<Msg<'_>> {
    use id::*;
    if p.len() < 2 {
        return None;
    }
    let need = |n: usize| if p.len() >= n { Some(()) } else { None };
    Some(match p[1] {
        MSG_SYS_INIT => {
            need(4)?;
            Msg::SysInit {
                error: p[2],
                properties: p[3],
                data: &p[4..],
            }
        }
        MSG_SYS_PROPERTY_INFO => {
            need(4)?;
            Msg::PropertyInfo {
                property: p[3],
                data: &p[4..],
            }
        }
        MSG_SYS_DEBUG => {
            need(6)?;
            Msg::Debug {
                level: p[2],
                data: &p[6..],
            }
        }
        MSG_EVENT_NOTIFY => {
            need(6)?;
            Msg::Event {
                session: p[2],
                event: p[3],
                data1: p[4],
                data2: p[5],
            }
        }
        MSG_SYS_SESSION_INIT => {
            need(4)?;
            Msg::SessionInit {
                session: p[2],
                error: p[3],
            }
        }
        MSG_SESSION_EMPTY_BUFFER => {
            need(9)?;
            Msg::EmptyBufferDone {
                session: p[2],
                error: p[3],
                filled_len: p[5],
                tag: p[6],
                addr: p[7],
            }
        }
        // the uncompressed plane-0 layout (a decoder's output)
        MSG_SESSION_FILL_BUFFER => {
            need(25)?;
            Msg::FillBufferDone {
                session: p[2],
                error: p[5],
                timestamp: (p[6] as u64) << 32 | p[7] as u64,
                flags: p[8],
                filled_len: p[13],
                offset: p[14],
                width: p[15],
                height: p[16],
                tag: p[21],
                addr: p[23],
            }
        }
        kind @ (MSG_SYS_SESSION_END
        | MSG_SESSION_LOAD_RESOURCES
        | MSG_SESSION_START
        | MSG_SESSION_STOP) => {
            need(4)?;
            Msg::SessionDone {
                kind,
                session: p[2],
                error: p[3],
            }
        }
        kind => Msg::Other { kind },
    })
}

/// A string packed into words (little endian), up to its NUL or `buf`'s end.
pub fn text<'b>(words: &[u32], buf: &'b mut [u8]) -> &'b [u8] {
    let mut n = 0;
    'words: for w in words {
        for b in w.to_le_bytes() {
            if b == 0 || n == buf.len() {
                break 'words;
            }
            buf[n] = b;
            n += 1;
        }
    }
    &buf[..n]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Vec<u32> {
        vec![0xdead_beef; (UC_REGION_SIZE / 4) as usize]
    }

    #[test]
    fn layout_matches_linux() {
        assert_eq!(TABLE_BYTES, 192);
        assert_eq!(SFR_OFFSET, 0x25_9000);
        assert_eq!(UC_REGION_SIZE, 3 << 20);
        let mut m = mem();
        init(&mut m[..], 0x8000_0000);
        assert_eq!(&m[..6], &[0, 192, 24, 56, 3, 3]);
        // the msg queue's header: status, start, type, size, ..., rx_req
        let h = 6 + 14;
        assert_eq!(m[h], 1);
        assert_eq!(m[h + 1], 0x8000_0000 + 192 + QUEUE_BYTES);
        assert_eq!(m[h + 2], 0x0101_0001);
        assert_eq!(m[h + 3], QUEUE_BYTES / 4);
        assert_eq!(m[h + 8], 1);
        assert_eq!(m[6 + 28 + 8], 0, "no interrupts for the debug queue");
        assert_eq!(m[(SFR_OFFSET / 4) as usize], 4096);
    }

    #[test]
    fn write_then_read_back() {
        let mut m = mem();
        init(&mut m[..], 0);
        assert_eq!(write(&mut m[..], Queue::Cmd, &cmd::sys_init()), Ok(true));
        assert_eq!(m[qhdr(Queue::Cmd) + Q_WRITE], 3);
        assert_eq!(
            &m[ring(Queue::Cmd)..ring(Queue::Cmd) + 3],
            &[12, 0x10001, 1]
        );
        // read it as if Venus had sent it on the cmd ring
        let mut out = [0u32; 16];
        assert_eq!(read(&mut m[..], Queue::Cmd, &mut out), Ok(3));
        assert_eq!(&out[..3], &[12, 0x10001, 1]);
        assert_eq!(read(&mut m[..], Queue::Cmd, &mut out), Err(Error::Empty));
    }

    #[test]
    fn rings_wrap_around() {
        let mut m = mem();
        init(&mut m[..], 0);
        let h = qhdr(Queue::Msg);
        m[h + Q_READ] = RING_WORDS - 2;
        m[h + Q_WRITE] = RING_WORDS - 2;
        let pkt = cmd::session_init(7, 2, 0x2);
        assert_eq!(write(&mut m[..], Queue::Msg, &pkt), Ok(true));
        assert_eq!(m[h + Q_WRITE], 3);
        assert_eq!(
            m[ring(Queue::Msg)],
            7,
            "the third word (the session) wrapped to the start"
        );
        let mut out = [0u32; 8];
        assert_eq!(read(&mut m[..], Queue::Msg, &mut out), Ok(5));
        assert_eq!(&out[..5], &pkt);
        assert_eq!(
            m[h + Q_RX_REQ],
            1,
            "empty again: interrupt on the next message"
        );
    }

    #[test]
    fn full_and_bad() {
        let mut m = mem();
        init(&mut m[..], 0);
        let h = qhdr(Queue::Cmd);
        m[h + Q_READ] = 5;
        m[h + Q_WRITE] = 3; // 2 words free
        assert_eq!(
            write(&mut m[..], Queue::Cmd, &cmd::sys_init()),
            Err(Error::Full)
        );
        assert_eq!(m[h + Q_TX_REQ], 1);
        assert_eq!(
            write(&mut m[..], Queue::Cmd, &[8, 1, 2]),
            Err(Error::Bad),
            "size word mismatch"
        );
        let d = qhdr(Queue::Debug);
        m[d + Q_WRITE] = 4;
        m[ring(Queue::Debug)] = 6; // not a multiple of 4
        assert_eq!(read(&mut m[..], Queue::Debug, &mut [0; 8]), Err(Error::Bad));
        assert_eq!(m[d + Q_READ], 4, "dropped up to the writer");
        m[d + Q_WRITE] = RING_WORDS; // out of range
        assert_eq!(read(&mut m[..], Queue::Debug, &mut [0; 8]), Err(Error::Bad));
    }

    fn words(s: &[u8]) -> Vec<u32> {
        let mut v = s.to_vec();
        v.resize(s.len().div_ceil(4) * 4 + 4, 0);
        v.chunks(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    #[test]
    fn parses_replies() {
        let p = [24, id::MSG_SYS_INIT, 0, 2, 0x1003, 0x2];
        assert_eq!(
            parse(&p),
            Some(Msg::SysInit {
                error: 0,
                properties: 2,
                data: &[0x1003, 0x2]
            })
        );
        let v = words(b"14:VIDEO.VE.5.2-00074-PROD-1");
        let mut p = vec![0, id::MSG_SYS_PROPERTY_INFO, 1, id::PROP_SYS_IMAGE_VERSION];
        p.extend(&v);
        p[0] = p.len() as u32 * 4;
        let Some(Msg::PropertyInfo { property: 6, data }) = parse(&p) else {
            panic!()
        };
        let mut b = [0u8; 64];
        assert_eq!(text(data, &mut b), b"14:VIDEO.VE.5.2-00074-PROD-1");
        let mut short = [0u8; 4];
        assert_eq!(text(data, &mut short), b"14:V");
        let mut p = vec![0, id::MSG_SYS_DEBUG, 8, 5, 0, 0];
        p.extend(words(b"err"));
        let Some(Msg::Debug { level: 8, data }) = parse(&p) else {
            panic!()
        };
        assert_eq!(text(data, &mut b), b"err");
        assert_eq!(parse(&[16, id::MSG_SYS_INIT]), None);
        assert_eq!(
            parse(&[24, id::MSG_EVENT_NOTIFY, 0, 1, 0x1006, 0]),
            Some(Msg::Event {
                session: 0,
                event: id::EVENT_SYS_ERROR,
                data1: 0x1006,
                data2: 0
            })
        );
    }

    #[test]
    fn packet_sizes_match_their_first_word() {
        let (sb, n) = cmd::session_set_buffers(1, id::BUFFER_INPUT, 0x10000, 0, 0x8030_0000, 0);
        assert_eq!(sb[0], n as u32 * 4);
        assert_eq!(sb[7], 1);
        let (sb, n) = cmd::session_set_buffers(
            1,
            id::BUFFER_OUTPUT,
            0x10000,
            0x1000,
            0x8040_0000,
            0x8050_0000,
        );
        assert_eq!((sb[0], n, sb[9]), (40, 10, 0x8050_0000));
        for p in [
            &cmd::sys_init()[..],
            &cmd::sys_get_property(6),
            &cmd::sys_debug_config(0x18),
            &cmd::sys_power_control(true),
            &cmd::session(id::CMD_SESSION_START, 1),
            &cmd::session_empty_buffer(1, 0x1_0000_0002, 0, 0x8030_0000, 4096, 100, 9),
            &cmd::session_fill_buffer(1, 0, 0x8040_0000, 0x10000, 3, 0),
        ] {
            assert_eq!(p[0] as usize, p.len() * 4, "{:x}", p[1]);
        }
    }

    #[test]
    fn sfr_text() {
        let mut m = mem();
        init(&mut m[..], 0);
        let w = (SFR_OFFSET / 4) as usize + 1;
        for (i, x) in words(b"err_fatal: wdog").iter().enumerate() {
            m[w + i] = *x;
        }
        let mut b = [0u8; 32];
        assert_eq!(sfr(&m[..], &mut b), b"err_fatal: wdog");
    }
}
