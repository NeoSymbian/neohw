// SPDX-License-Identifier: Apache-2.0
//! A decode session (docs hardware/venus.md VN5), in the order Linux's `vdec.c` and `helpers.c` use on Venus v4
//! (facts only; the code is ours). A state machine with no I/O: [`Port`] sends the packets and allocates the memory,
//! and the host feeds every message of this session to [`Decoder::on_msg`].
//!
//! The order:
//! 1. `SESSION_INIT`; then the session's properties at the smallest size (96x96, as Linux): vcodec0, the input
//!    size, the conceal colour, the work mode, and the two outputs. Venus v4 always decodes into UBWC pictures
//!    (OUTPUT, the DPB, ours and never read); a second stream (OUTPUT2) gets the same pictures as linear NV12;
//! 2. the buffer requirements, then the sizes and counts, then the requirements again for the internal buffers
//!    (scratch and persist), `SET_BUFFERS`, `LOAD_RESOURCES`, `START`: the input flows from here;
//! 3. the firmware reads the stream's first headers and sends `SEQUENCE_CHANGED` with the real size. The outputs are
//!    set up again at that size, the scratch buffers are released and given again, the DPB and NV12 buffers are
//!    allocated, `SESSION_CONTINUE`, and every output buffer is queued (`FILL_BUFFER`);
//! 4. pictures come back on OUTPUT2 ([`Out::Frame`]); the host reads one and gives it back ([`Decoder::release`]).
//!
//! [`Decoder::flush`] drops everything queued (a seek), [`Decoder::drain`] queues the end of the stream, and
//! [`Decoder::close`] runs `STOP`, `RELEASE_RESOURCES`, the internal buffers' release and `SESSION_END`.

use crate::id::*;
use crate::{BufReq, Msg, SeqChange, bufreqs, cmd, prop, seq_change};
use alloc::vec::Vec;

/// Linux frame_width_min/height_min for v4: the session starts at this size.
pub const MIN_SIZE: u32 = 96;
/// Linux VB2_MAX_FRAME (before 6.8): what the outputs' BUFFER_COUNT_ACTUAL says the host may queue.
const MAX_FRAMES: u32 = 32;
/// Input buffers at least (Linux: what the client asks for, at least the firmware's minimum).
const MIN_INPUTS: u32 = 6;
/// Linux NUM_MBS_720P: work mode 2 above it.
const MBS_720P: u32 = 3600;
/// DPB tags start here, apart from the picture slots (Linux's DPB ids start at VB2_MAX_FRAME).
const DPB_TAG: u32 = 0x100;
/// Linux's VP9 firmware workaround: at least 11 output buffers.
const VP9_MIN_OUTPUTS: u32 = 11;
/// Pictures beyond the firmware's minimum, for a client that holds some (NeoVideo 1.1 SHARED: the browser keeps up to 4
/// queued or on screen, GL6). With none spare Venus starves, stops taking input, and a DECODE waits for ever (Linux:
/// the minimum plus the buffers the client asks for).
const HOST_PICTURES: u32 = 6;

const fn align(v: u32, a: u32) -> u32 {
    (v + a - 1) & !(a - 1)
}

/// Linear NV12 as Venus lays it out (Linux get_framesize_raw_nv12): the stride, the Y plane's rows, the UV plane's
/// offset, and the whole buffer's size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Nv12 {
    pub stride: u32,
    pub y_rows: u32,
    pub uv_offset: u32,
    pub uv_rows: u32,
    pub size: u32,
}

impl Nv12 {
    pub fn new(width: u32, height: u32) -> Self {
        let stride = align(width, 128);
        let y_rows = align(height, 32);
        let uv_rows = align(height.div_ceil(2), 16);
        Nv12 {
            stride,
            y_rows,
            uv_offset: stride * y_rows,
            uv_rows,
            size: align(stride * y_rows + stride * uv_rows, 4096),
        }
    }
}

/// NV12 UBWC's buffer size (Linux get_framesize_raw_nv12_ubwc).
pub fn ubwc_size(width: u32, height: u32) -> u32 {
    let y_meta = align(
        align(width.div_ceil(32), 64) * align(height.div_ceil(8), 16),
        4096,
    );
    let y_stride = align(width, 128);
    let y = align(y_stride * align(height, 32), 4096);
    let uv_meta = align(
        align((width / 2).div_ceil(16), 64) * align((height / 2).div_ceil(8), 16),
        4096,
    );
    let uv = align(y_stride * align(height / 2, 32), 4096);
    align(
        y_meta + y + uv_meta + uv + (16 << 10).max(y_stride * 48),
        4096,
    )
}

/// A compressed buffer's size for a picture size (Linux venus_helper_get_framesz).
pub fn input_size(width: u32, height: u32) -> u32 {
    let mut sz = align(height, 32) * align(width, 32) * 3 / 2 / 2;
    if width < 1280 || height < 720 {
        sz *= 8;
    }
    align(sz, 4096)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Vp9,
}

impl Codec {
    fn hfi(self) -> u32 {
        match self {
            Codec::H264 => CODEC_H264,
            Codec::Vp9 => CODEC_VP9,
        }
    }
}

/// What a buffer is for: the host maps it uncached (internal and input) or cached (the NV12 pictures it reads).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Memory {
    /// Venus only: scratch, persist, the DPB
    Internal,
    /// the host writes the bitstream
    Input,
    /// Venus writes NV12, the host reads it
    Output,
}

/// A buffer in Venus's window; `handle` and `base` belong to the [`Port`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Buf {
    pub iova: u32,
    pub size: u32,
    pub handle: i32,
    pub base: usize,
}

pub trait Port {
    /// Put a packet on the cmd queue (and ring the doorbell).
    fn send(&mut self, pkt: &[u32]) -> Result<(), i32>;
    fn alloc(&mut self, size: u32, mem: Memory) -> Result<Buf, i32>;
    fn free(&mut self, buf: Buf);
}

/// Where the session is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// setting up; the input isn't taken yet
    Opening,
    /// started: the input flows; pictures come once the stream's size is known and the outputs are set up
    Running,
    /// a flush is under way
    Flushing,
    /// [`Decoder::close`] is under way
    Closing,
    Closed,
    /// the firmware refused something or reported an error (its error code); [`Decoder::close`] still ends it
    Failed(u32),
}

/// What a message gave the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Out {
    /// A picture in OUTPUT2 slot `slot` ([`Decoder::picture`]); give it back with [`Decoder::release`].
    Frame {
        slot: usize,
        pts_us: i64,
        flags: u32,
    },
    /// The stream's last picture is out ([`Decoder::drain`]).
    End,
    /// The stream's size is known and the outputs are set up.
    Configured,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Own {
    /// the host has it and nothing in it
    Idle,
    /// queued to Venus
    Venus,
    /// given to the host as a picture: not queued until released
    Host,
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    buf: Buf,
    own: Own,
    /// Venus still reads it as a reference (READONLY): not queued again until RELEASE_BUFFER_REFERENCE
    held: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    None,
    Init,
    /// the requirements, at setup's step 1 or 2, or the reconfiguration's
    Req(u8),
    LoadResources,
    Start,
    /// releasing the scratch buffers before the reconfiguration gives them again (internal index)
    Release(usize),
    Flush,
    Stop,
    ReleaseResources,
    /// releasing every internal buffer on close
    CloseRelease(usize),
    End,
}

pub struct Decoder {
    pub session: u32,
    codec: Codec,
    state: State,
    wait: Wait,
    /// the coded size the outputs are set up for, and the picture inside it
    width: u32,
    height: u32,
    crop: (u32, u32, u32, u32),
    seq: Option<SeqChange>,
    max_input: u32,
    inputs: Vec<Slot>,
    dpb: Vec<Slot>,
    pictures: Vec<Slot>,
    internal: Vec<(u32, Buf)>,
    opened: bool,
    started: bool,
    draining: bool,
}

impl Decoder {
    /// `width` x `height`: the container's size if known (0: 1080p), for the input buffers' size only.
    pub fn new(session: u32, codec: Codec, width: u32, height: u32) -> Self {
        let (w, h) = if width == 0 || height == 0 {
            (1920, 1088)
        } else {
            (width, height)
        };
        Decoder {
            session,
            codec,
            state: State::Opening,
            wait: Wait::None,
            width: MIN_SIZE,
            height: MIN_SIZE,
            crop: (0, 0, MIN_SIZE, MIN_SIZE),
            seq: None,
            max_input: input_size(w, h),
            inputs: Vec::new(),
            dpb: Vec::new(),
            pictures: Vec::new(),
            internal: Vec::new(),
            opened: false,
            started: false,
            draining: false,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// `START` was done: the firmware took the session.
    pub fn started(&self) -> bool {
        self.started
    }

    /// The outputs are set up: pictures can come.
    pub fn configured(&self) -> bool {
        !self.pictures.is_empty()
    }

    /// The picture's layout (coded size) and its visible part: (left, top, width, height).
    pub fn layout(&self) -> (Nv12, (u32, u32, u32, u32)) {
        (Nv12::new(self.width, self.height), self.crop)
    }

    pub fn picture(&self, slot: usize) -> Option<&Buf> {
        self.pictures.get(slot).map(|s| &s.buf)
    }

    pub fn seq(&self) -> Option<SeqChange> {
        self.seq
    }

    /// Memory held, in bytes (all buffers).
    pub fn memory(&self) -> u64 {
        let s = |v: &[Slot]| v.iter().map(|s| s.buf.size as u64).sum::<u64>();
        s(&self.inputs)
            + s(&self.dpb)
            + s(&self.pictures)
            + self.internal.iter().map(|b| b.1.size as u64).sum::<u64>()
    }

    pub fn open(&mut self, port: &mut dyn Port) -> Result<(), i32> {
        port.send(&cmd::session_init(
            self.session,
            SESSION_TYPE_DEC,
            self.codec.hfi(),
        ))?;
        self.wait = Wait::Init;
        Ok(())
    }

    fn set<const N: usize>(&self, port: &mut dyn Port, p: (u32, [u32; N])) -> Result<(), i32> {
        port.send(cmd::session_set_property(self.session, p).words())
    }

    fn ask_requirements(&mut self, port: &mut dyn Port, step: u8) -> Result<(), i32> {
        port.send(cmd::session_get_property(self.session, PROP_BUFFER_REQUIREMENTS).words())?;
        self.wait = Wait::Req(step);
        Ok(())
    }

    /// Linux vdec_output_conf's properties: the work mode, UBWC on OUTPUT (the DPB), NV12 on OUTPUT2.
    fn output_conf(&self, port: &mut dyn Port) -> Result<(), i32> {
        let mbs = align(self.height, 16) * align(self.width, 16) / 256;
        let progressive = self.seq.is_none_or(|s| s.progressive);
        let mode = if mbs <= MBS_720P || !progressive {
            1
        } else {
            2
        };
        self.set(port, prop::work_mode(mode))?;
        self.set(port, prop::format(BUFFER_OUTPUT2, COLOR_NV12))?;
        self.set(port, prop::multi_stream(BUFFER_OUTPUT, false))?;
        self.set(port, prop::multi_stream(BUFFER_OUTPUT2, true))?;
        self.set(port, prop::format(BUFFER_OUTPUT, COLOR_NV12_UBWC))?;
        self.set(
            port,
            prop::frame_size(BUFFER_OUTPUT2, self.width, self.height),
        )
    }

    /// After the first requirements: the outputs' sizes (checked against Venus's) and every count.
    fn sizes_and_counts(&mut self, port: &mut dyn Port, reqs: &[BufReq]) -> Result<(), i32> {
        let (nv12, ubwc) = (
            Nv12::new(self.width, self.height).size,
            ubwc_size(self.width, self.height),
        );
        let get = |k| {
            reqs.iter()
                .find(|r| r.kind == k)
                .copied()
                .unwrap_or_default()
        };
        if get(BUFFER_OUTPUT).size > ubwc || get(BUFFER_OUTPUT2).size > nv12 {
            return Err(-6); // KErrArgument: Linux's -EINVAL, Venus wants more than the format's size
        }
        self.set(port, prop::buffer_size(BUFFER_OUTPUT2, nv12))?;
        self.set(port, prop::buffer_size(BUFFER_OUTPUT, ubwc))?;
        self.set(
            port,
            prop::buffer_count(BUFFER_INPUT, self.input_count(reqs)),
        )?;
        self.set(port, prop::buffer_count(BUFFER_OUTPUT, MAX_FRAMES))?;
        self.set(port, prop::buffer_count(BUFFER_OUTPUT2, MAX_FRAMES))
    }

    fn input_count(&self, reqs: &[BufReq]) -> u32 {
        let n = reqs
            .iter()
            .find(|r| r.kind == BUFFER_INPUT)
            .map_or(0, |r| r.count_min);
        if self.inputs.is_empty() {
            n.max(MIN_INPUTS)
        } else {
            self.inputs.len() as u32
        }
    }

    /// Allocate and give Venus the internal buffers of `kinds` (each `count_actual` x `size`, Linux
    /// intbufs_set_buffer).
    fn give_internal(
        &mut self,
        port: &mut dyn Port,
        reqs: &[BufReq],
        kinds: &[u32],
    ) -> Result<(), i32> {
        for r in reqs
            .iter()
            .filter(|r| kinds.contains(&r.kind) && r.size > 0)
        {
            for _ in 0..r.count_actual {
                let b = port.alloc(r.size, Memory::Internal)?;
                self.internal.push((r.kind, b));
                let (p, n) = cmd::session_set_buffers(self.session, r.kind, b.size, 0, b.iova, 0);
                port.send(&p[..n])?;
            }
        }
        Ok(())
    }

    fn fill(&mut self, port: &mut dyn Port, dpb: bool, i: usize) -> Result<(), i32> {
        let (s, stream, tag) = if dpb {
            (&mut self.dpb[i], 0, DPB_TAG + i as u32)
        } else {
            (&mut self.pictures[i], 1, i as u32)
        };
        s.own = Own::Venus;
        let b = s.buf;
        port.send(&cmd::session_fill_buffer(
            self.session,
            stream,
            b.iova,
            b.size,
            tag,
            0,
        ))
    }

    /// Queue every idle output buffer: the DPB, then the pictures not held as references.
    fn fill_idle(&mut self, port: &mut dyn Port) -> Result<(), i32> {
        for i in 0..self.dpb.len() {
            if self.dpb[i].own == Own::Idle {
                self.fill(port, true, i)?;
            }
        }
        for i in 0..self.pictures.len() {
            if self.pictures[i].own == Own::Idle && !self.pictures[i].held {
                self.fill(port, false, i)?;
            }
        }
        Ok(())
    }

    /// The firmware's requirements arrived (`step`: 0, 1 setup; 2, 3 reconfiguration).
    fn on_requirements(
        &mut self,
        port: &mut dyn Port,
        step: u8,
        reqs: &[BufReq],
    ) -> Result<Option<Out>, i32> {
        match step {
            0 | 2 => {
                self.sizes_and_counts(port, reqs)?;
                if step == 2 {
                    // Linux intbufs_realloc: the scratch buffers go back, one reply each, then come again at this size
                    return self.release_scratch(port, 0).map(|_| None);
                }
                self.ask_requirements(port, step + 1)?;
            }
            1 => {
                self.give_internal(
                    port,
                    reqs,
                    &[
                        BUFFER_SCRATCH,
                        BUFFER_SCRATCH_1,
                        BUFFER_SCRATCH_2,
                        BUFFER_PERSIST,
                        BUFFER_PERSIST_1,
                    ],
                )?;
                let size = reqs
                    .iter()
                    .find(|r| r.kind == BUFFER_INPUT)
                    .map_or(0, |r| r.size)
                    .max(self.max_input);
                for _ in 0..self.input_count(reqs) {
                    let buf = port.alloc(size, Memory::Input)?;
                    self.inputs.push(Slot {
                        buf,
                        own: Own::Idle,
                        held: false,
                    });
                }
                port.send(&cmd::session(CMD_SESSION_LOAD_RESOURCES, self.session))?;
                self.wait = Wait::LoadResources;
            }
            _ => {
                self.give_internal(
                    port,
                    reqs,
                    &[BUFFER_SCRATCH, BUFFER_SCRATCH_1, BUFFER_SCRATCH_2],
                )?;
                let out = reqs
                    .iter()
                    .find(|r| r.kind == BUFFER_OUTPUT)
                    .map_or(0, |r| r.count_min);
                let mut count = out.max(self.seq.map_or(0, |s| s.buf_count)).max(1);
                if self.codec == Codec::Vp9 {
                    count = count.max(VP9_MIN_OUTPUTS);
                }
                let (nv12, ubwc) = (
                    Nv12::new(self.width, self.height).size,
                    ubwc_size(self.width, self.height),
                );
                for _ in 0..count {
                    let buf = port.alloc(ubwc, Memory::Internal)?;
                    self.dpb.push(Slot {
                        buf,
                        own: Own::Idle,
                        held: false,
                    });
                }
                for _ in 0..count + HOST_PICTURES {
                    let buf = port.alloc(nv12, Memory::Output)?;
                    self.pictures.push(Slot {
                        buf,
                        own: Own::Idle,
                        held: false,
                    });
                }
                port.send(&cmd::session(CMD_SESSION_CONTINUE, self.session))?;
                self.fill_idle(port)?;
                self.wait = Wait::None;
                return Ok(Some(Out::Configured));
            }
        }
        Ok(None)
    }

    fn is_scratch(kind: u32) -> bool {
        matches!(kind, BUFFER_SCRATCH | BUFFER_SCRATCH_1 | BUFFER_SCRATCH_2)
    }

    /// Release the next scratch buffer from internal index `from`; with none left, free them and ask again.
    fn release_scratch(&mut self, port: &mut dyn Port, from: usize) -> Result<(), i32> {
        if let Some(i) = (from..self.internal.len()).find(|&i| Self::is_scratch(self.internal[i].0))
        {
            let (kind, b) = self.internal[i];
            port.send(cmd::session_release_buffers(self.session, kind, b.size, b.iova).words())?;
            self.wait = Wait::Release(i);
            return Ok(());
        }
        let mut i = 0;
        while i < self.internal.len() {
            if Self::is_scratch(self.internal[i].0) {
                port.free(self.internal.remove(i).1);
            } else {
                i += 1;
            }
        }
        self.ask_requirements(port, 3)
    }

    /// The stream's size is known (SEQUENCE_CHANGED): set the outputs up for it.
    fn reconfigure(&mut self, port: &mut dyn Port, s: SeqChange) -> Result<(), i32> {
        if self.configured() {
            return Err(-5); // shortcut: KErrNotSupported for a size change mid-stream; the client starts a new session
        }
        if s.bit_depth == BITDEPTH_10 || s.width == 0 || s.height == 0 {
            return Err(-5); // shortcut: 10-bit streams (P010) aren't set up; software decodes them
        }
        self.seq = Some(s);
        (self.width, self.height) = (s.width, s.height);
        self.crop = s.crop.unwrap_or((0, 0, s.width, s.height));
        self.output_conf(port)?;
        self.ask_requirements(port, 2)
    }

    /// A free input buffer to write the next packet into: its index and buffer. `None` while setting up, flushing,
    /// or with all of them queued.
    pub fn input(&self) -> Option<(usize, Buf)> {
        if self.state != State::Running || self.wait != Wait::None && !self.started || self.draining
        {
            return None;
        }
        self.inputs
            .iter()
            .position(|s| s.own == Own::Idle)
            .map(|i| (i, self.inputs[i].buf))
    }

    /// Queue input slot `i` holding `len` bytes (one frame: an access unit, a VP9 superframe).
    pub fn queue(
        &mut self,
        port: &mut dyn Port,
        i: usize,
        len: u32,
        pts_us: i64,
        flags: u32,
    ) -> Result<(), i32> {
        let s = self.inputs.get_mut(i).ok_or(-6)?;
        if s.own != Own::Idle || len > s.buf.size {
            return Err(-6);
        }
        s.own = Own::Venus;
        let b = s.buf;
        port.send(&cmd::session_empty_buffer(
            self.session,
            pts_us as u64,
            flags,
            b.iova,
            b.size,
            len,
            i as u32,
        ))
    }

    /// The end of the stream: an empty input with EOS (Linux). The last picture comes as [`Out::End`].
    pub fn drain(&mut self, port: &mut dyn Port) -> Result<(), i32> {
        let (i, _) = self.input().ok_or(-14)?; // KErrInUse: no input free yet
        self.queue(port, i, 0, 0, FLAG_EOS)?;
        self.draining = true;
        Ok(())
    }

    /// The host is done with picture `slot`: it goes back to Venus (unless still a reference).
    pub fn release(&mut self, port: &mut dyn Port, slot: usize) -> Result<(), i32> {
        let s = self.pictures.get_mut(slot).ok_or(-6)?;
        if s.own != Own::Host {
            return Ok(());
        }
        s.own = Own::Idle;
        if !s.held && self.state == State::Running {
            self.fill(port, false, slot)?;
        }
        Ok(())
    }

    /// Drop everything queued (a seek). The input is taken again once the flush is done; the next packet should be
    /// a key frame.
    pub fn flush(&mut self, port: &mut dyn Port) -> Result<(), i32> {
        if self.state != State::Running || !self.started {
            return Ok(());
        }
        port.send(cmd::session_flush(self.session, FLUSH_ALL).words())?;
        self.state = State::Flushing;
        self.wait = Wait::Flush;
        Ok(())
    }

    /// End the session. Its buffers are freed once it is [`State::Closed`] (or with [`Decoder::free`] if Venus
    /// doesn't answer).
    pub fn close(&mut self, port: &mut dyn Port) -> Result<(), i32> {
        self.state = State::Closing;
        if self.started {
            port.send(&cmd::session(CMD_SESSION_STOP, self.session))?;
            self.wait = Wait::Stop;
        } else if self.opened {
            self.end(port)?;
        } else {
            self.free(port);
        }
        Ok(())
    }

    fn end(&mut self, port: &mut dyn Port) -> Result<(), i32> {
        port.send(&cmd::session(CMD_SYS_SESSION_END, self.session))?;
        self.wait = Wait::End;
        Ok(())
    }

    fn close_release(&mut self, port: &mut dyn Port, i: usize) -> Result<(), i32> {
        if let Some(&(kind, b)) = self.internal.get(i) {
            port.send(cmd::session_release_buffers(self.session, kind, b.size, b.iova).words())?;
            self.wait = Wait::CloseRelease(i);
            return Ok(());
        }
        self.end(port)
    }

    /// Free every buffer (after `SESSION_END`, or when Venus stopped answering).
    pub fn free(&mut self, port: &mut dyn Port) {
        for s in self
            .inputs
            .drain(..)
            .chain(self.dpb.drain(..))
            .chain(self.pictures.drain(..))
        {
            port.free(s.buf);
        }
        for (_, b) in self.internal.drain(..) {
            port.free(b);
        }
        self.state = State::Closed;
        self.wait = Wait::None;
    }

    fn fail(&mut self, error: u32) {
        if self.state != State::Closing {
            self.state = State::Failed(error);
        }
    }

    /// Handle one message from the msg queue. Messages of other sessions are ignored. A refused step makes the
    /// session [`State::Failed`].
    pub fn on_msg(&mut self, port: &mut dyn Port, msg: &Msg) -> Option<Out> {
        match self.step(port, msg) {
            Ok(o) => o,
            Err(e) => {
                self.fail(e as u32);
                None
            }
        }
    }

    fn step(&mut self, port: &mut dyn Port, msg: &Msg) -> Result<Option<Out>, i32> {
        let me = self.session;
        match *msg {
            Msg::SessionInit { session, error } if session == me => {
                if error != 0 {
                    self.fail(error);
                    return Ok(None);
                }
                self.opened = true;
                // Linux decide_core, session init, vdec_set_properties, vdec_output_conf
                self.set(port, prop::cores(1))?;
                self.set(port, prop::frame_size(BUFFER_INPUT, MIN_SIZE, MIN_SIZE))?;
                self.set(port, prop::conceal_color(0x0080_8010, 0x0802_0010))?;
                self.output_conf(port)?;
                self.ask_requirements(port, 0)?;
            }
            Msg::SessionProperty {
                session,
                property: PROP_BUFFER_REQUIREMENTS,
                data,
            } if session == me => {
                if let Wait::Req(step) = self.wait {
                    let reqs: Vec<BufReq> = bufreqs(data).collect();
                    return self.on_requirements(port, step, &reqs);
                }
            }
            Msg::SessionDone {
                kind,
                session,
                error,
            } if session == me => {
                let closing = self.state == State::Closing;
                if error != 0 && !closing {
                    self.fail(error);
                    return Ok(None);
                }
                match (kind, self.wait) {
                    (MSG_SESSION_LOAD_RESOURCES, Wait::LoadResources) => {
                        port.send(&cmd::session(CMD_SESSION_START, me))?;
                        self.wait = Wait::Start;
                    }
                    (MSG_SESSION_START, Wait::Start) => {
                        self.started = true;
                        self.state = State::Running;
                        self.wait = Wait::None;
                    }
                    (MSG_SESSION_RELEASE_BUFFERS, Wait::Release(i)) => {
                        self.release_scratch(port, i + 1)?
                    }
                    (MSG_SESSION_FLUSH, Wait::Flush) => {
                        self.state = State::Running;
                        self.wait = Wait::None;
                        self.draining = false;
                        for s in &mut self.inputs {
                            s.own = Own::Idle;
                        }
                        // what Venus gave back during the flush is queued again (Linux queue_dpb_bufs)
                        self.fill_idle(port)?;
                    }
                    (MSG_SESSION_STOP, Wait::Stop) => {
                        port.send(&cmd::session(CMD_SESSION_RELEASE_RESOURCES, me))?;
                        self.wait = Wait::ReleaseResources;
                    }
                    (MSG_SESSION_RELEASE_RESOURCES, Wait::ReleaseResources) => {
                        self.close_release(port, 0)?
                    }
                    (MSG_SESSION_RELEASE_BUFFERS, Wait::CloseRelease(i)) => {
                        self.close_release(port, i + 1)?
                    }
                    (MSG_SYS_SESSION_END, Wait::End) => self.free(port),
                    _ => {}
                }
            }
            Msg::EmptyBufferDone { session, tag, .. } if session == me => {
                if let Some(s) = self.inputs.get_mut(tag as usize) {
                    s.own = Own::Idle;
                }
            }
            Msg::FillBufferDone {
                session,
                stream,
                flags,
                filled_len,
                timestamp,
                tag,
                ..
            } if session == me => {
                if stream == 0 {
                    // a DPB buffer back (a flush, the end): queued again when the input resumes
                    if let Some(s) = self.dpb.get_mut(tag.wrapping_sub(DPB_TAG) as usize) {
                        s.own = Own::Idle;
                    }
                    return Ok(None);
                }
                let slot = tag as usize;
                let Some(s) = self.pictures.get_mut(slot) else {
                    return Ok(None);
                };
                s.held = flags & FLAG_READONLY != 0;
                let eos = flags & FLAG_EOS != 0;
                let bad = flags & (FLAG_DATACORRUPT | FLAG_DROP_FRAME) != 0;
                if self.state == State::Running && filled_len > 0 && !bad {
                    s.own = Own::Host;
                    return Ok(Some(Out::Frame {
                        slot,
                        pts_us: timestamp as i64,
                        flags,
                    }));
                }
                s.own = Own::Idle;
                if self.state == State::Running && !s.held && !eos {
                    self.fill(port, false, slot)?;
                }
                if eos {
                    self.draining = false;
                    return Ok(Some(Out::End));
                }
            }
            Msg::Event {
                session,
                event,
                data1,
                data2,
                ext,
            } if session == me || event == EVENT_SYS_ERROR => match event {
                EVENT_SEQUENCE_CHANGED => {
                    let s = seq_change(data1, data2, ext).ok_or(-20)?; // KErrCorrupt
                    self.reconfigure(port, s)?;
                }
                EVENT_RELEASE_BUFFER_REFERENCE => {
                    // ext: packet_buffer, extradata_buffer, output_tag
                    if let Some(i) = ext.get(2).map(|&t| t as usize)
                        && let Some(s) = self.pictures.get_mut(i)
                    {
                        s.held = false;
                        if s.own == Own::Idle && self.state == State::Running {
                            self.fill(port, false, i)?;
                        }
                    }
                }
                _ => self.fail(data1.max(1)),
            },
            _ => {}
        }
        Ok(None)
    }
}

/// Split an H.264 Annex B stream (start codes) into access units, for the test mode: a new one starts at an AUD,
/// SPS, PPS or SEI after a picture's slices, or at a slice whose first_mb_in_slice is 0 (its first bit is 1).
/// Returns the units' (start, end) byte ranges.
pub fn access_units(s: &[u8]) -> Vec<(usize, usize)> {
    // the NAL units' starts (at their start codes) and their first header byte
    let mut nals = Vec::new();
    let mut i = 0;
    while i + 3 <= s.len() {
        if s[i] == 0 && s[i + 1] == 0 && s[i + 2] == 1 {
            let start = if i > 0 && s[i - 1] == 0 { i - 1 } else { i };
            nals.push((start, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units = Vec::new();
    let (mut start, mut has_slice) = (None::<usize>, false);
    for &(at, hdr) in &nals {
        let Some(&b) = s.get(hdr) else { break };
        let kind = b & 0x1f;
        let slice = kind == 1 || kind == 5;
        let first_mb_zero = slice && s.get(hdr + 1).is_some_and(|&x| x & 0x80 != 0);
        let begins = has_slice && (matches!(kind, 6..=9) || first_mb_zero);
        if begins && let Some(st) = start {
            units.push((st, at));
            start = None;
            has_slice = false;
        }
        start.get_or_insert(at);
        has_slice |= slice;
    }
    if let Some(st) = start {
        units.push((st, s.len()));
    }
    units
}

/// Rewrite avcC samples (each NAL unit behind a `len`-byte big-endian length) as Annex B (a 4-byte start code each)
/// into `out`; `None` if a length runs past the end.
pub fn avcc_to_annexb(sample: &[u8], len: usize, out: &mut Vec<u8>) -> Option<()> {
    let mut i = 0;
    while i < sample.len() {
        let n = sample
            .get(i..i + len)?
            .iter()
            .fold(0usize, |a, &b| a << 8 | b as usize);
        i += len;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(sample.get(i..i + n)?);
        i += n;
    }
    Some(())
}

/// The reverse, for the NeoVideo client test: an Annex B access unit (start codes) as avcC samples with 4-byte
/// lengths, appended to `out`. Bytes before the first start code are dropped.
pub fn annexb_to_avcc(au: &[u8], out: &mut Vec<u8>) {
    let mut starts = Vec::new(); // (start code, payload)
    let mut i = 0;
    while i + 3 <= au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            starts.push((if i > 0 && au[i - 1] == 0 { i - 1 } else { i }, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    for (k, &(_, from)) in starts.iter().enumerate() {
        let to = starts.get(k + 1).map_or(au.len(), |n| n.0);
        out.extend_from_slice(&((to - from) as u32).to_be_bytes());
        out.extend_from_slice(&au[from..to]);
    }
}

/// An avcC record's NAL length size and its parameter sets as Annex B (sent before the first picture).
pub fn avcc_config(c: &[u8]) -> Option<(usize, Vec<u8>)> {
    let len = (*c.get(4)? & 3) as usize + 1;
    let mut out = Vec::new();
    let mut i = 5;
    for mask in [0x1f, 0xff] {
        let n = (*c.get(i)? & mask) as usize;
        i += 1;
        for _ in 0..n {
            let l = u16::from_be_bytes([*c.get(i)?, *c.get(i + 1)?]) as usize;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(c.get(i + 2..i + 2 + l)?);
            i += 2 + l;
        }
    }
    Some((len, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    /// A firmware stand-in: records the packets, answers what Venus answers.
    #[derive(Default)]
    struct Fake {
        sent: Vec<Vec<u32>>,
        next_iova: u32,
        allocs: Vec<(u32, Memory)>,
        freed: usize,
    }

    impl Port for Fake {
        fn send(&mut self, pkt: &[u32]) -> Result<(), i32> {
            assert_eq!(pkt[0] as usize, pkt.len() * 4, "size word of {:x}", pkt[1]);
            self.sent.push(pkt.to_vec());
            Ok(())
        }
        fn alloc(&mut self, size: u32, mem: Memory) -> Result<Buf, i32> {
            let iova = 0x8000_0000 + self.next_iova;
            self.next_iova += align(size, 4096);
            self.allocs.push((size, mem));
            Ok(Buf {
                iova,
                size,
                handle: 0,
                base: 0,
            })
        }
        fn free(&mut self, _: Buf) {
            self.freed += 1;
        }
    }

    impl Fake {
        fn kinds(&self) -> Vec<u32> {
            self.sent.iter().map(|p| p[1]).collect()
        }
        fn take(&mut self) -> Vec<Vec<u32>> {
            core::mem::take(&mut self.sent)
        }
    }

    const S: u32 = 0x5e55;

    fn done(kind: u32) -> Vec<u32> {
        vec![16, kind, S, 0]
    }

    fn reqs(dpb_min: u32) -> Vec<u32> {
        let mut p = vec![0, MSG_SESSION_PROPERTY_INFO, S, 1, PROP_BUFFER_REQUIREMENTS];
        for (kind, size, min, actual) in [
            (BUFFER_INPUT, 0x10_0000, 2, 2),
            (BUFFER_OUTPUT, 0x1000, dpb_min, dpb_min),
            (BUFFER_OUTPUT2, 0x1000, dpb_min, dpb_min),
            (BUFFER_SCRATCH, 0x8000, 1, 1),
            (BUFFER_SCRATCH_1, 0, 0, 0),
            (BUFFER_PERSIST, 0x2000, 1, 2),
        ] {
            p.extend([kind, size, 0, min, 0, actual, 1, 4096]);
        }
        p[0] = p.len() as u32 * 4;
        p
    }

    fn feed(d: &mut Decoder, f: &mut Fake, p: &[u32]) -> Option<Out> {
        d.on_msg(f, &parse(p).unwrap())
    }

    /// Open and start a session, then the stream's size arrives: 1920x1088 with a 1080 crop.
    fn started() -> (Decoder, Fake) {
        let mut f = Fake::default();
        let mut d = Decoder::new(S, Codec::H264, 1920, 1080);
        d.open(&mut f).unwrap();
        assert_eq!(
            f.take(),
            vec![vec![
                20,
                CMD_SYS_SESSION_INIT,
                S,
                SESSION_TYPE_DEC,
                CODEC_H264
            ]]
        );
        feed(&mut d, &mut f, &[16, MSG_SYS_SESSION_INIT, S, 0]);
        let sent = f.take();
        let props: Vec<u32> = sent
            .iter()
            .filter(|p| p[1] == CMD_SESSION_SET_PROPERTY)
            .map(|p| p[4])
            .collect();
        assert_eq!(
            props,
            [
                PROP_VIDEOCORES_USAGE,
                PROP_FRAME_SIZE,
                PROP_VDEC_CONCEAL_COLOR,
                PROP_WORK_MODE,
                PROP_UNCOMPRESSED_FORMAT_SELECT,
                PROP_VDEC_MULTI_STREAM,
                PROP_VDEC_MULTI_STREAM,
                PROP_UNCOMPRESSED_FORMAT_SELECT,
                PROP_FRAME_SIZE
            ]
        );
        assert_eq!(
            sent[1],
            [
                32,
                CMD_SESSION_SET_PROPERTY,
                S,
                1,
                PROP_FRAME_SIZE,
                BUFFER_INPUT,
                96,
                96
            ]
        );
        assert_eq!(sent[3][5], 1, "work mode 1 at 96x96");
        assert_eq!(
            sent.last().unwrap(),
            &[20, CMD_SESSION_GET_PROPERTY, S, 1, PROP_BUFFER_REQUIREMENTS]
        );
        assert_eq!(d.input(), None, "no input before START");

        feed(&mut d, &mut f, &reqs(4));
        let sent = f.take();
        assert_eq!(sent.len(), 6, "2 sizes, 3 counts, the requirements again");
        assert_eq!(sent[2][5..8], [BUFFER_INPUT, 6, 6], "at least 6 inputs");
        feed(&mut d, &mut f, &reqs(4));
        // scratch 1 x 0x8000, persist 2 x 0x2000 (count_actual), the empty scratch_1 skipped
        let sb: Vec<_> = f
            .sent
            .iter()
            .filter(|p| p[1] == CMD_SESSION_SET_BUFFERS)
            .map(|p| (p[3], p[4]))
            .collect();
        assert_eq!(
            sb,
            [
                (BUFFER_SCRATCH, 0x8000),
                (BUFFER_PERSIST, 0x2000),
                (BUFFER_PERSIST, 0x2000)
            ]
        );
        assert_eq!(f.kinds().last(), Some(&CMD_SESSION_LOAD_RESOURCES));
        let inputs: Vec<_> = f.allocs.iter().filter(|a| a.1 == Memory::Input).collect();
        assert_eq!(inputs.len(), 6);
        assert_eq!(
            inputs[0].0,
            input_size(1920, 1080),
            "the container's size beats Venus's 1 MB"
        );
        f.take();
        feed(&mut d, &mut f, &done(MSG_SESSION_LOAD_RESOURCES));
        assert_eq!(f.take(), vec![vec![12, CMD_SESSION_START, S]]);
        feed(&mut d, &mut f, &done(MSG_SESSION_START));
        assert_eq!(d.state(), State::Running);
        (d, f)
    }

    fn seq_event() -> Vec<u32> {
        let mut p = vec![
            0,
            MSG_EVENT_NOTIFY,
            S,
            EVENT_SEQUENCE_CHANGED,
            SEQ_INSUFFICIENT,
            4,
        ];
        p.extend([PROP_FRAME_SIZE, BUFFER_OUTPUT, 1920, 1088]);
        p.extend([PROP_VDEC_PIC_STRUCT, 1]);
        p.extend([0x0e00_0000]); // unknown: no payload
        p.extend([EXTRADATA_INPUT_CROP, 28, 1, 1, 0, 0, 1920, 1080]);
        p[0] = p.len() as u32 * 4;
        p
    }

    fn configured() -> (Decoder, Fake) {
        let (mut d, mut f) = started();
        let (i, b) = d.input().unwrap();
        d.queue(&mut f, i, 1000, 33_000, 0).unwrap();
        assert_eq!(
            f.take(),
            vec![cmd::session_empty_buffer(S, 33_000, 0, b.iova, b.size, 1000, 0).to_vec()]
        );
        assert_eq!(feed(&mut d, &mut f, &seq_event()), None);
        let sent = f.take();
        assert_eq!(sent[0][4..6], [PROP_WORK_MODE, 2], "work mode 2 above 720p");
        assert_eq!(sent[5][4..8], [PROP_FRAME_SIZE, BUFFER_OUTPUT2, 1920, 1088]);
        feed(&mut d, &mut f, &reqs(5));
        let sent = f.take();
        assert_eq!(sent[0][5..7], [BUFFER_OUTPUT2, Nv12::new(1920, 1088).size]);
        assert_eq!(sent[2][5..8], [BUFFER_INPUT, 6, 6], "the inputs stay");
        assert_eq!(
            sent.last().unwrap()[1..4],
            [CMD_SESSION_RELEASE_BUFFERS, S, BUFFER_SCRATCH]
        );
        feed(&mut d, &mut f, &done(MSG_SESSION_RELEASE_BUFFERS));
        assert_eq!(f.take().last().unwrap()[1], CMD_SESSION_GET_PROPERTY);
        assert_eq!(f.freed, 1, "the old scratch buffer");
        assert_eq!(feed(&mut d, &mut f, &reqs(5)), Some(Out::Configured));
        let k = f.kinds();
        assert_eq!(k[0], CMD_SESSION_SET_BUFFERS, "the scratch buffer again");
        assert_eq!(k[1], CMD_SESSION_CONTINUE);
        let fills: Vec<_> = f
            .sent
            .iter()
            .filter(|p| p[1] == CMD_SESSION_FILL_BUFFER)
            .map(|p| (p[3], p[7]))
            .collect();
        assert_eq!(
            fills.len(),
            10 + HOST_PICTURES as usize,
            "5 DPB, 5 + the host's pictures"
        );
        assert_eq!(fills[0], (0, DPB_TAG));
        assert_eq!(fills[5], (1, 0));
        f.take();
        let (l, c) = d.layout();
        assert_eq!((l.stride, l.y_rows, l.uv_offset), (1920, 1088, 1920 * 1088));
        assert_eq!(c, (0, 0, 1920, 1080));
        (d, f)
    }

    fn fbd(stream: u32, tag: u32, filled: u32, flags: u32, pts: u64) -> Vec<u32> {
        let mut p = vec![0u32; 25];
        p[1] = MSG_SESSION_FILL_BUFFER;
        p[2] = S;
        p[3] = stream;
        p[6] = (pts >> 32) as u32;
        p[7] = pts as u32;
        p[8] = flags;
        p[13] = filled;
        p[21] = tag;
        p[0] = 100;
        p
    }

    #[test]
    fn decodes_and_recycles_pictures() {
        let (mut d, mut f) = configured();
        let out = feed(&mut d, &mut f, &fbd(1, 3, 3_000_000, 0, 33_000));
        assert_eq!(
            out,
            Some(Out::Frame {
                slot: 3,
                pts_us: 33_000,
                flags: 0
            })
        );
        assert!(f.sent.is_empty(), "held by the host");
        d.release(&mut f, 3).unwrap();
        assert_eq!(
            f.take()[0][1..8],
            [
                CMD_SESSION_FILL_BUFFER,
                S,
                1,
                0,
                d.picture(3).unwrap().size,
                0,
                3
            ]
        );
        // a dropped picture goes straight back
        assert_eq!(
            feed(&mut d, &mut f, &fbd(1, 2, 0, FLAG_DROP_FRAME, 0)),
            None
        );
        assert_eq!(f.take().len(), 1);
        // a reference held by Venus waits for RELEASE_BUFFER_REFERENCE
        feed(&mut d, &mut f, &fbd(1, 1, 100, FLAG_READONLY, 0));
        d.release(&mut f, 1).unwrap();
        assert!(f.sent.is_empty());
        let ev = [
            36,
            MSG_EVENT_NOTIFY,
            S,
            EVENT_RELEASE_BUFFER_REFERENCE,
            0,
            0,
            0x8100_0000,
            0,
            1,
        ];
        feed(&mut d, &mut f, &ev);
        assert_eq!(f.take()[0][7], 1);
        // inputs come back with EMPTY_BUFFER_DONE
        assert_eq!(d.input().unwrap().0, 1);
        feed(
            &mut d,
            &mut f,
            &[36, MSG_SESSION_EMPTY_BUFFER, S, 0, 0, 1000, 0, 0, 0],
        );
        assert_eq!(d.input().unwrap().0, 0);
    }

    #[test]
    fn flush_drain_and_close() {
        let (mut d, mut f) = configured();
        d.flush(&mut f).unwrap();
        assert_eq!(f.take(), vec![vec![16, CMD_SESSION_FLUSH, S, FLUSH_ALL]]);
        assert_eq!(d.input(), None);
        // everything comes back empty during a flush: nothing for the host
        assert_eq!(feed(&mut d, &mut f, &fbd(1, 0, 0, 0, 0)), None);
        assert_eq!(feed(&mut d, &mut f, &fbd(0, DPB_TAG + 2, 0, 0, 0)), None);
        assert!(f.sent.is_empty());
        feed(&mut d, &mut f, &[20, MSG_SESSION_FLUSH, S, 0, FLUSH_ALL]);
        let fills: Vec<_> = f.take().iter().map(|p| (p[3], p[7])).collect();
        assert_eq!(fills, [(0, DPB_TAG + 2), (1, 0)]);
        // the end: an empty EOS input, then the last picture
        d.drain(&mut f).unwrap();
        assert_eq!(f.take()[0][5], FLAG_EOS);
        assert_eq!(d.input(), None, "no input after the end");
        assert_eq!(
            feed(&mut d, &mut f, &fbd(1, 4, 0, FLAG_EOS, 0)),
            Some(Out::End)
        );
        // close: stop, release resources, each internal buffer, end; then everything is freed
        d.close(&mut f).unwrap();
        for (expect, reply) in [
            (CMD_SESSION_STOP, MSG_SESSION_STOP),
            (CMD_SESSION_RELEASE_RESOURCES, MSG_SESSION_RELEASE_RESOURCES),
            (CMD_SESSION_RELEASE_BUFFERS, MSG_SESSION_RELEASE_BUFFERS),
            (CMD_SESSION_RELEASE_BUFFERS, MSG_SESSION_RELEASE_BUFFERS),
            (CMD_SESSION_RELEASE_BUFFERS, MSG_SESSION_RELEASE_BUFFERS),
            (CMD_SYS_SESSION_END, MSG_SYS_SESSION_END),
        ] {
            assert_eq!(f.take().iter().map(|p| p[1]).collect::<Vec<_>>(), [expect]);
            feed(&mut d, &mut f, &done(reply));
        }
        assert_eq!(d.state(), State::Closed);
        assert_eq!(
            f.freed,
            f.allocs.len() + 1 - 1,
            "every buffer freed (the old scratch counted once)"
        );
    }

    #[test]
    fn errors_fail_the_session() {
        let (mut d, mut f) = started();
        feed(
            &mut d,
            &mut f,
            &[24, MSG_EVENT_NOTIFY, S, EVENT_SESSION_ERROR, 0x100b, 0],
        );
        assert_eq!(d.state(), State::Failed(0x100b));
        let mut d = Decoder::new(S, Codec::Vp9, 0, 0);
        d.open(&mut f).unwrap();
        feed(&mut d, &mut f, &[16, MSG_SYS_SESSION_INIT, S, 0x1009]);
        assert_eq!(d.state(), State::Failed(0x1009));
        // another session's messages don't count
        let (mut d, mut f) = started();
        feed(
            &mut d,
            &mut f,
            &[24, MSG_EVENT_NOTIFY, S + 1, EVENT_SESSION_ERROR, 1, 0],
        );
        assert_eq!(d.state(), State::Running);
        // a 10-bit stream isn't set up
        let mut p = vec![
            0,
            MSG_EVENT_NOTIFY,
            S,
            EVENT_SEQUENCE_CHANGED,
            SEQ_INSUFFICIENT,
            2,
        ];
        p.extend([
            PROP_FRAME_SIZE,
            2,
            640,
            480,
            PROP_VDEC_PIXEL_BITDEPTH,
            2,
            BITDEPTH_10,
        ]);
        p[0] = p.len() as u32 * 4;
        feed(&mut d, &mut f, &p);
        assert_eq!(d.state(), State::Failed(-5i32 as u32));
    }

    #[test]
    fn sizes_match_linux() {
        assert_eq!(Nv12::new(1920, 1080).size, 3_133_440);
        assert_eq!(Nv12::new(1280, 720).uv_offset, 1280 * 736);
        assert_eq!(ubwc_size(1920, 1088) % 4096, 0);
        assert!(ubwc_size(1920, 1088) > Nv12::new(1920, 1088).size);
        assert_eq!(input_size(1920, 1080), 1_568_768);
        assert_eq!(input_size(96, 96), 57_344);
    }

    #[test]
    fn seq_change_parses_linux_layouts() {
        let p = seq_event();
        let Some(Msg::Event {
            data1, data2, ext, ..
        }) = parse(&p)
        else {
            panic!()
        };
        let s = seq_change(data1, data2, ext).unwrap();
        assert_eq!(
            (s.width, s.height, s.crop, s.progressive),
            (1920, 1088, Some((0, 0, 1920, 1080)), true)
        );
        assert_eq!(seq_change(7, 0, &[]), None);
        assert_eq!(
            seq_change(SEQ_SUFFICIENT, 1, &[PROP_FRAME_SIZE, 2]),
            None,
            "short"
        );
    }

    #[test]
    fn splits_access_units() {
        // SPS, PPS, IDR slice (first_mb 0), slice (first_mb != 0), then a P slice starting the next picture
        let s = [
            0, 0, 0, 1, 0x67, 1, 2, //
            0, 0, 0, 1, 0x68, 3, //
            0, 0, 1, 0x65, 0x88, 4, //
            0, 0, 1, 0x65, 0x40, 5, //
            0, 0, 0, 1, 0x41, 0x9a, 6, //
            0, 0, 0, 1, 0x09, 0x10, //
            0, 0, 0, 1, 0x41, 0x9a, 7,
        ];
        assert_eq!(access_units(&s), [(0, 25), (25, 32), (32, s.len())]);
        assert!(access_units(&[]).is_empty());
    }

    #[test]
    fn avcc_conversion() {
        let mut out = Vec::new();
        avcc_to_annexb(&[0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x41], 4, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 1, 0, 0, 0, 1, 0x41]);
        assert_eq!(avcc_to_annexb(&[0, 0, 0, 9, 1], 4, &mut out), None);
        // version 1, profile, compat, level, 0xff (4-byte lengths), 1 SPS of 2, 1 PPS of 1
        let c = [1, 0x64, 0, 0x28, 0xff, 0xe1, 0, 2, 0x67, 9, 1, 0, 1, 0x68];
        let (len, ps) = avcc_config(&c).unwrap();
        assert_eq!(len, 4);
        assert_eq!(ps, [0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68]);
        assert_eq!(avcc_config(&c[..9]), None);
    }

    #[test]
    fn annexb_to_avcc_round_trip() {
        let au = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 0, 0, 2, 9,
        ];
        let mut avcc = Vec::new();
        annexb_to_avcc(&au, &mut avcc);
        let want = [
            0, 0, 0, 3, 0x67, 1, 2, 0, 0, 0, 2, 0x68, 3, 0, 0, 0, 5, 0x65, 0, 0, 2, 9,
        ];
        assert_eq!(avcc, want);
        let mut back = Vec::new();
        avcc_to_annexb(&avcc, 4, &mut back).unwrap();
        assert_eq!(
            back,
            [
                0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 0, 0, 2, 9
            ]
        );
    }
}
