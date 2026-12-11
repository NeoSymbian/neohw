// SPDX-License-Identifier: Apache-2.0
//! APR, the ADSP's packet protocol (docs/hardware/modem.md C6), and the call-audio sequence over it: the TDM ports the
//! earpiece/speaker amps and the mic sit on, then a voice path the modem's call audio flows through. Each GLINK
//! message on "apr_audio_svc" is one APR packet: a 20-byte header {hdr_field, pkt_size, src svc/domain/port,
//! dest svc/domain/port, token, opcode} and the payload. Commands are acked by APR_BASIC_RSP_RESULT {opcode, status}.
//! Facts (opcodes, layouts, the C1 values) from Linux apr.c, q6core.c, q6afe.c, q6afe-dai.c and the sdm670 q6voice
//! (q6mvm.c, q6cvp.c, q6voice.c), as the phone ran them under C1 Linux; C1's uninitialised bytes are zeros here and
//! its media-format channel-map bug is not copied.
//! One command at a time: the next goes out when the last is acked (or timed out). The codecs are powered between
//! the ports and the voice path (Out::Codecs), because the amps' PLLs lock to the TDM bit clock.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::vec::Vec;

const DOMAIN_ADSP: u8 = 4;
const DOMAIN_APPS: u8 = 5;
pub const SVC_CORE: u8 = 3;
pub const SVC_AFE: u8 = 4;
pub const SVC_ASM: u8 = 7;
pub const SVC_ADM: u8 = 8;
// Wire facts: Linux sound/soc/qcom/qdsp6/{q6asm,q6adm}.c. Original encoder below.
const ASM_MAP: u32 = 0x10d92;
const ASM_MAP_RSP: u32 = 0x10d93;
const ASM_UNMAP: u32 = 0x10d94;
const ASM_OPEN: u32 = 0x10db3;
const ASM_FMT: u32 = 0x10d98;
const ASM_RUN: u32 = 0x10daa;
const ASM_WRITE: u32 = 0x10dab;
/// The upper word of every ASM buffer address: the ADSP picks the apps-SMMU stream of its DMA from it. Linux's
/// q6asm-dai sends `phys | sid << 32` with sid = the DTB's `iommus` stream 0x1801 & 0xf; with 0 the ADSP read through
/// stream 0x1800 and the ringtone's first write froze the whole phone (2026-11-14). The kernel maps 0x1801 (AudioMem).
pub const ASM_SID: u32 = 1;
const ASM_WRITTEN: u32 = 0x10d99;
const ASM_PAUSE: u32 = 0x10bd3;
const ASM_CLOSE: u32 = 0x10bcd;
const ADM_OPEN: u32 = 0x10326;
const ADM_OPEN_RSP: u32 = 0x10329;
const ADM_CLOSE: u32 = 0x10327;
const ADM_ROUTE: u32 = 0x10325;
const RING_PORT: u16 = 0x0101;
/// The ringtone loop: 2 s of 48 kHz mono PCM16. The kernel's AudioMem region holds [`RING_REGION`] bytes.
pub const RING_BYTES: usize = 192_000;
/// The ASM-mapped region (the kernel's KAudioBytes).
pub const RING_REGION: u32 = 0x40000;
/// Media (NeoAudio, docs/hardware/audio.md): [`MEDIA_SLOTS`] periods of [`MEDIA_PERIOD`] bytes, after the ringtone's bytes in
/// the same region, each published to the ADSP on its own (the kernel's per-range AudioMem tickets).
pub const MEDIA_OFFSET: u32 = 0x30000;
/// 20 ms of 48 kHz mono S16 (stereo on headphones: twice this, [`Audio::media_period`])
pub const MEDIA_PERIOD: usize = 1920;
/// A media slot's room in the region: one stereo period (mono periods use its first half)
pub const MEDIA_STRIDE: usize = 2 * MEDIA_PERIOD;
pub const MEDIA_SLOTS: usize = 8;
/// Leaving media waits this long for the periods in flight to come back before closing the stream anyway.
const MEDIA_DRAIN_MS: u64 = 1000;
/// Recording (A5): [`MEDIA_SLOTS`] read buffers of [`MEDIA_PERIOD`] bytes after the media periods; a second ASM
/// session (port 0x0201) reads the mic's TX path (ADM from PRIMARY_TDM_TX), 48 kHz mono S16.
pub const REC_OFFSET: u32 = 0x38000;
const REC_PORT: u16 = 0x0201;
// Wire facts: Linux sound/soc/qcom/qdsp6/q6asm.c (open read v3, the PCM encoder config block, read v2, read done v2)
const ASM_OPEN_READ: u32 = 0x10db4;
const ASM_READ: u32 = 0x10dac; // ASM_DATA_CMD_READ_V2 (WRITE_V2 is 0x10dab); 0x10db5 is unsupported (status 3)
const ASM_READ_DONE: u32 = 0x10d9a;
const ASM_ENCDEC: u32 = 0x10c10;
const ASM_ENC_CFG_PCM: u32 = 0x10da3;

pub const SVC_MVM: u8 = 9;
pub const SVC_CVP: u8 = 0x0b;
const HDR_FIELD_SEQ_CMD: u16 = 0x0250;
const HDR: usize = 20;
pub const BASIC_RSP_RESULT: u32 = 0x0001_10e8;

const CORE_GET_STATE: u32 = 0x0001_290c;
const CORE_GET_STATE_RSP: u32 = 0x0001_290d;
const AFE_DEVICE_START: u32 = 0x0001_00e5;
const AFE_DEVICE_STOP: u32 = 0x0001_00e6;
const AFE_SET_PARAM_V2: u32 = 0x0001_00ef;
const AFE_SVC_SET_PARAM: u32 = 0x0001_00f3;
const MVM_CREATE_PASSIVE: u32 = 0x0001_10ff;
const MVM_DUAL_CONTROL: u32 = 0x0001_1327;
const MVM_ATTACH: u32 = 0x0001_123e;
const MVM_DETACH: u32 = 0x0001_123f;
const MVM_START: u32 = 0x0001_1190;
const MVM_STOP: u32 = 0x0001_1192;
const CVP_CREATE_V3: u32 = 0x0001_3169;
const CVP_SET_PARAM_V2: u32 = 0x0001_133d;
const CVP_TOPOLOGY_COMMIT: u32 = 0x0001_3198;
const CVP_ENABLE: u32 = 0x0001_00c6;
const CVP_DISABLE: u32 = 0x0001_10e1;
const DESTROY_SESSION: u32 = 0x0001_003c;

/// The ports: PRIMARY_TDM_TX_0 (the mic, RT5514) and SECONDARY_TDM_RX_0 (the amps), (AFE index, port id, clock id)
pub const MIC: (u16, u16, u32) = (25, 0x9001, 0x200);
pub const SPK: (u16, u16, u32) = (40, 0x9010, 0x202);
/// The 3.5 mm jack (A8): headphones on INT0 MI2S RX (port 0x102e, bit clock 0x10f, 48 kHz x 16 x 2 = 1.536 MHz),
/// the internal codec's 9.6 MHz MCLK (0x305, a service clock). Linux q6afe.c / q6afe-dai.c facts; the bonito DTB's
/// dai 0x89 and clock 0x33.
pub const HPH: (u16, u16, u32) = (0x89, 0x102e, 0x10f);
const MCLK: (u16, u16, u32) = (0x33, 0, 0x305);
/// The headset's mic (A8): INT3 MI2S TX (port 0x1035, bit clock 0x112), the same I2S format; the DTB's dai 0x90.
pub const HSMIC: (u16, u16, u32) = (0x90, 0x1035, 0x112);
/// The OnePlus 6T (docs fajita.md OP12d): the WCD9340 on SLIMbus. SLIMBUS_0_RX (the earpiece, the codec's RX0 port
/// on channel 144) and SLIMBUS_0_TX (the handset mic, the codec's TX7 on channel 135), 48 kHz 16-bit mono; the
/// tokens are ours. Linux q6afe/q6afe-dai and the OnePlus voice routing (SLIM_0_RX/TX for VoiceMMode1) facts.
pub const SLIM_RX: (u16, u16, u32) = (0x40, 0x4000, 0);
pub const SLIM_TX: (u16, u16, u32) = (0x41, 0x4001, 0);
/// The 6T's loudspeaker (OP12e): the TFA9894 on QUATERNARY_MI2S_RX (port 0x1006, its bit clock QUAD_MI2S_IBIT 0x106),
/// on the SD1 line (the live DT's rx-lines 0x2), the ADSP the I2S master
pub const QUAT: (u16, u16, u32) = (0x42, 0x1006, 0x106);
pub const SLIM_RX_CH: u8 = 144;
pub const SLIM_TX_CH: u8 = 128 + 7;
const I2S_BCLK_HZ: u32 = 1_536_000;
const MCLK_HZ: u32 = 9_600_000;
const BCLK_HZ: u32 = 6_144_000; // 48 kHz x 8 slots x 16 bits
/// VoiceMMode1: our APR port for the voice sessions, and the modem's session name
const VOICE_PATH: u16 = 6;
const VOICE_SESSION: &[u8] = b"11C05000";
/// the ADSP's built-in voice topologies (TX: single-mic echo cancellation + noise suppression, RX: default), the voice
/// driver's defaults. C1's UCM ids (0x1000fffc, 0x10010f87) commit under Linux but not here (status 1, even with
/// Linux's exact packets, C6 2026-11-09); these commit, enable and attach.
const TOPOLOGY: (u32, u32) = (0x0001_0f71, 0x0001_0f77);
/// Linux waits 3 s for an AFE answer; a voice start can take a while too
const ACK_TIMEOUT_MS: u64 = 3000;
const CORE_TRIES: u32 = 30;

/// One APR command packet (sent with src_svc = dest_svc = `svc`, as Linux's apr_send_pkt).
pub fn packet(
    svc: u8,
    src_port: u16,
    dest_port: u16,
    token: u32,
    opcode: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut p = Vec::with_capacity(HDR + payload.len());
    p.extend_from_slice(&HDR_FIELD_SEQ_CMD.to_le_bytes());
    p.extend_from_slice(&((HDR + payload.len()) as u16).to_le_bytes());
    p.extend_from_slice(&[svc, DOMAIN_APPS]);
    p.extend_from_slice(&src_port.to_le_bytes());
    p.extend_from_slice(&[svc, DOMAIN_ADSP]);
    p.extend_from_slice(&dest_port.to_le_bytes());
    p.extend_from_slice(&token.to_le_bytes());
    p.extend_from_slice(&opcode.to_le_bytes());
    p.extend_from_slice(payload);
    p
}

/// An inbound packet: its source service and port (a new session's handle), token, opcode and payload.
#[derive(Debug, PartialEq, Eq)]
pub struct Rsp<'a> {
    pub svc: u8,
    pub src_port: u16,
    pub token: u32,
    pub opcode: u32,
    pub payload: &'a [u8],
}

impl<'a> Rsp<'a> {
    pub fn parse(p: &'a [u8]) -> Option<Self> {
        let u16at = |at: usize| Some(u16::from_le_bytes(p.get(at..at + 2)?.try_into().ok()?));
        let u32at = |at: usize| Some(u32::from_le_bytes(p.get(at..at + 4)?.try_into().ok()?));
        let hdr_len = ((u16at(0)? >> 4) & 0xf) as usize * 4;
        if hdr_len < HDR || u16at(2)? as usize != p.len() || p.len() < hdr_len {
            return None;
        }
        Some(Rsp {
            svc: p[4],
            src_port: u16at(6)?,
            token: u32at(12)?,
            opcode: u32at(16)?,
            payload: &p[hdr_len..],
        })
    }

    /// APR_BASIC_RSP_RESULT: (the command's opcode, status; 0 = ok)
    pub fn result(&self) -> Option<(u32, u32)> {
        let w = |at: usize| {
            Some(u32::from_le_bytes(
                self.payload.get(at..at + 4)?.try_into().ok()?,
            ))
        };
        (self.opcode == BASIC_RSP_RESULT).then(|| Some((w(0)?, w(4)?)))?
    }
}

fn le32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn le16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}

/// The in-band set-param header {address 0, mem handle 0, module, param, size, 0} and the data.
fn param(module: u32, param: u32, data: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    for _ in 0..3 {
        le32(&mut v, 0);
    }
    le32(&mut v, module);
    le32(&mut v, param);
    le16(&mut v, data.len() as u16);
    le16(&mut v, 0);
    v.extend_from_slice(data);
    v
}

/// AFE CLOCK_SET: the port's TDM bit clock (the ADSP is the clock master), attribute INVERT_COUPLE_NO as q6afe-dai.
pub fn afe_clock(port: (u16, u16, u32), on: bool) -> Vec<u8> {
    let mut d = Vec::new();
    le32(&mut d, 1);
    le32(&mut d, port.2);
    le32(&mut d, if on { BCLK_HZ } else { 0 });
    le16(&mut d, 4);
    le16(&mut d, 0);
    le32(&mut d, on as u32);
    let mut pl = Vec::new();
    le32(&mut pl, 12 + d.len() as u32);
    pl.extend_from_slice(&param(0x0001_028f, 0x0001_0290, &d)); // after the u32 size: lsw, msw, handle, module...
    packet(SVC_AFE, 0, 0, port.0 as u32, AFE_SVC_SET_PARAM, &pl)
}

/// AFE CLOCK_SET for an I2S port's bit clock or the codec's MCLK: `hz`, attribute 1 (COUPLE_NO), root 0.
pub fn afe_clock_hz(port: (u16, u16, u32), hz: u32, on: bool) -> Vec<u8> {
    let mut d = Vec::new();
    le32(&mut d, 1);
    le32(&mut d, port.2);
    le32(&mut d, if on { hz } else { 0 });
    le16(&mut d, 1);
    le16(&mut d, 0);
    le32(&mut d, on as u32);
    let mut pl = Vec::new();
    le32(&mut pl, 12 + d.len() as u32);
    pl.extend_from_slice(&param(0x0001_028f, 0x0001_0290, &d));
    packet(SVC_AFE, 0, 0, port.0 as u32, AFE_SVC_SET_PARAM, &pl)
}

/// AFE I2S config: 16 bits, SD0, stereo, word select from the ADSP, 48 kHz, PCM; padded to the port-config union
/// (36 bytes) as Linux.
pub fn afe_i2s_config(port: (u16, u16, u32)) -> Vec<u8> {
    afe_i2s_config_line(port, 1)
}

/// The same on data line `sd` (1 = SD0, 2 = SD1, ...: AFE_PORT_I2S_SDn)
pub fn afe_i2s_config_line(port: (u16, u16, u32), sd: u16) -> Vec<u8> {
    let mut d = Vec::new();
    le32(&mut d, 1);
    for x in [16u16, sd, 1, 1] {
        le16(&mut d, x);
    }
    le32(&mut d, 48_000);
    le16(&mut d, 0);
    le16(&mut d, 0);
    d.resize(36, 0);
    afe_port_param(port, 0x0001_020c, 0x0001_020d, &d)
}

fn afe_port_param(port: (u16, u16, u32), module: u32, id: u32, data: &[u8]) -> Vec<u8> {
    let mut pl = Vec::new();
    le16(&mut pl, port.1);
    le16(&mut pl, 12 + data.len() as u16);
    pl.extend_from_slice(&param(module, id, data));
    packet(SVC_AFE, 0, 0, port.0 as u32, AFE_SET_PARAM_V2, &pl)
}

/// TDM config: 2 channels, 48 kHz, 16-bit, short sync from the ADSP, 8 slots x 16 bits, slots 0-1, data delay 1
pub fn afe_tdm_config(port: (u16, u16, u32)) -> Vec<u8> {
    let mut d = Vec::new();
    for x in [1u32, 2, 48_000, 16] {
        le32(&mut d, x);
    }
    for x in [0u16, 0, 1, 8, 0, 0, 1, 16] {
        le16(&mut d, x);
    }
    le32(&mut d, 0x3);
    afe_port_param(port, 0x0001_020c, 0x0001_029d, &d)
}

/// Slot mapping: channel offsets {0, 4} as C1's machine driver (upstream sdm845 too), the rest unused
pub fn afe_slot_map(port: (u16, u16, u32)) -> Vec<u8> {
    let mut d = Vec::new();
    le32(&mut d, 1);
    le16(&mut d, 2);
    le16(&mut d, 16);
    le32(&mut d, 0);
    for x in [0u16, 4, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff, 0xffff] {
        le16(&mut d, x);
    }
    afe_port_param(port, 0x0001_028a, 0x0001_0297, &d)
}

/// AFE loopback (Dev tools' audio test): the mic's TX port fed straight to the amps' RX port, routing mode default.
/// Ids from Android's msm q6afe (AFE_MODULE_LOOPBACK, AFE_PARAM_ID_LOOPBACK_CONFIG v1): not seen in a capture yet.
pub fn afe_loopback(on: bool, mic: (u16, u16, u32), spk: (u16, u16, u32)) -> Vec<u8> {
    let mut d = Vec::new();
    le32(&mut d, 1);
    le16(&mut d, spk.1);
    le16(&mut d, 1);
    le16(&mut d, on as u16);
    le16(&mut d, 0);
    afe_port_param(mic, 0x0001_0205, 0x0001_020b, &d)
}

/// A SLIMbus port's config (AFE_PARAM_ID_SLIMBUS_CONFIG, module AUDIO_DEV_INTERFACE): minor 1, device 1 (0), 16-bit,
/// format 0, one channel on shared channel `ch`, 48 kHz (24 bytes, Linux q6afe facts)
pub fn afe_slim_config(port: (u16, u16, u32), ch: u8) -> Vec<u8> {
    let mut d = Vec::new();
    le32(&mut d, 1);
    for x in [0u16, 16, 0, 1] {
        le16(&mut d, x);
    }
    d.extend_from_slice(&[ch, 0, 0, 0, 0, 0, 0, 0]);
    le32(&mut d, 48_000);
    afe_port_param(port, 0x0001_020c, 0x0001_0212, &d)
}

pub fn afe_start(port: (u16, u16, u32), on: bool) -> Vec<u8> {
    let mut pl = Vec::new();
    le16(&mut pl, port.1);
    le16(&mut pl, 0);
    packet(
        SVC_AFE,
        0,
        0,
        port.0 as u32,
        if on {
            AFE_DEVICE_START
        } else {
            AFE_DEVICE_STOP
        },
        &pl,
    )
}

fn voice(svc: u8, handle: u16, opcode: u32, payload: &[u8]) -> Vec<u8> {
    packet(svc, VOICE_PATH, handle, 0, opcode, payload)
}

pub fn mvm_create() -> Vec<u8> {
    let mut name = [0u8; 20];
    name[..VOICE_SESSION.len()].copy_from_slice(VOICE_SESSION);
    voice(SVC_MVM, 0, MVM_CREATE_PASSIVE, &name)
}

pub fn cvp_create(mic: u16, spk: u16) -> Vec<u8> {
    let mut pl = Vec::new();
    le16(&mut pl, 2); // RX and TX
    le16(&mut pl, mic);
    le32(&mut pl, TOPOLOGY.0);
    le16(&mut pl, spk);
    le32(&mut pl, TOPOLOGY.1);
    le32(&mut pl, 0x0001_135e); // no network calibration
    le32(&mut pl, 0x0001_0f7c); // echo cancellation, internal mixing
    le16(&mut pl, 0xffff); // no echo reference port
    pl.extend_from_slice(&[0; 20]);
    voice(SVC_CVP, 0, CVP_CREATE_V3, &pl)
}

/// CVP set-param (module CVD generic): channel info or endpoint media format, RX (2 ch FL FR; 1 ch FC on a mono
/// SLIMbus earpiece) or TX (1 ch FC)
pub fn cvp_param(handle: u16, tx: bool, media: bool, mic: u16, spk: u16, rx_mono: bool) -> Vec<u8> {
    let (ch, map): (u16, &[u8]) = if tx || rx_mono {
        (1, &[3])
    } else {
        (2, &[1, 2])
    };
    let mut d = Vec::new();
    let id = if media {
        le32(&mut d, if tx { mic } else { spk } as u32);
        le16(&mut d, ch);
        le16(&mut d, 16);
        le32(&mut d, 48_000);
        if tx { 0x0001_3253 } else { 0x0001_3254 }
    } else {
        le32(&mut d, ch as u32);
        le32(&mut d, 16);
        if tx { 0x0001_328e } else { 0x0001_328f }
    };
    let mut m = [0u8; 8];
    m[..map.len()].copy_from_slice(map);
    d.extend_from_slice(&m);
    let mut pl = Vec::new();
    le32(&mut pl, 0); // in-band
    pl.extend_from_slice(&[0; 8]); // address
    le32(&mut pl, 12 + d.len() as u32);
    le32(&mut pl, 0x0001_316e); // VSS_MODULE_CVD_GENERIC
    le32(&mut pl, id);
    le16(&mut pl, d.len() as u16);
    le16(&mut pl, 0);
    pl.extend_from_slice(&d);
    voice(SVC_CVP, handle, CVP_SET_PARAM_V2, &pl)
}

/// One step of the sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cmd {
    CoreReady,
    Clock((u16, u16, u32)),
    TdmConfig((u16, u16, u32)),
    SlotMap((u16, u16, u32)),
    Port((u16, u16, u32), bool),
    /// not APR: the daemon powers the codecs (true) or stops them
    Codecs(bool),
    MvmCreate,
    DualControl,
    CvpCreate,
    CvpParam(bool, bool),
    TopologyCommit,
    CvpEnable(bool),
    Attach(bool),
    Voice(bool),
    Destroy(u8),
    Loopback(bool),
    AsmMap,
    AsmOpen,
    AsmFormat,
    AdmOpen,
    AdmRoute,
    AsmRun,
    Publish,
    AsmWrite,
    AsmPause,
    AsmClose,
    AsmUnmap,
    AdmClose,
    /// a clock at a frequency (the jack's MCLK and bit clock), on or off
    ClockHz((u16, u16, u32), u32, bool),
    I2sConfig((u16, u16, u32)),
    /// a SLIMbus port's config on its shared channel (the 6T)
    SlimConfig((u16, u16, u32), u8),
    AsmOpenRead,
    AsmEncCfg,
    AdmOpenTx,
    AdmRouteTx,
    AsmRunRead,
    AsmPauseRead,
    AsmCloseRead,
    AdmCloseTx,
}

/// What the daemon does next.
#[derive(Debug, PartialEq, Eq)]
pub enum Out {
    /// this packet to the ADSP's APR channel
    Send(Vec<u8>),
    /// power the codecs and amps (true) or stop them, then call `codecs_done`
    Codecs(bool),
    /// Publish the already copied PCM region; call publish_done after the HAL barrier.
    Publish,
    /// A matching DSP write completion relinquished this exact publication.
    Complete(u32, u32),
    Nothing,
}

/// What the audio runs: nothing, a call's voice path, or Dev tools' loopback test.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Off,
    Call,
    Test,
    Ring,
    /// NeoAudio's mix, streamed in periods
    Media,
    /// Media and recording: the mic read in periods too (A5)
    Duplex,
}

/// The audio state machine. Callers only say what they want ([`Audio::set`]); a running sequence is never cut
/// short: once it ends, the current mode is stopped and then the wanted one started. Cutting a stop short left a port
/// running that the next start started again, and the ADSP's AFE stopped answering (C6 2026-11-09).
#[derive(Default)]
pub struct Audio {
    queue: Vec<Cmd>,
    at: usize,
    /// the command in flight: (its opcode or 0 for Codecs, sent at)
    waiting: Option<(u32, u64)>,
    core_tries: u32,
    mvm: u16,
    cvp: u16,
    want: Mode,
    /// the mode the last queued sequence leads to
    is: Mode,
    pub failures: u32,
    broken: bool,
    pub pcm_phys: u32,
    pub pcm_generation: u32,
    map_handle: u32,
    copp: u16,
    ticket: u32,
    release: bool,
    last_token: u32,
    /// media periods the ADSP holds: (ticket, generation) per slot
    slots: [Option<(u32, u32)>; MEDIA_SLOTS],
    /// media periods it gave back, to release in the kernel
    releases: Vec<(u32, u32)>,
    /// when leaving media started waiting for the periods in flight
    drain_since: Option<u64>,
    /// the TX path's COPP (recording)
    copp_tx: u16,
    /// recording buffers the ADSP holds: (ticket, generation) per slot
    rec: [Option<(u32, u32)>; MEDIA_SLOTS],
    /// recorded buffers it gave back: (slot, ticket, generation, bytes), for the daemon to release and copy out
    recorded: Vec<(usize, u32, u32, u32)>,
    /// unmatched stream events logged (bounded)
    unmatched: u32,
    /// headphones are plugged in: media goes to the jack (the daemon sets it; a change restarts media)
    pub jack: bool,
    /// the running media path's output is the jack
    jack_is: bool,
    /// a headset with a mic is plugged in: recordings use it (the daemon sets it; a change restarts recording)
    pub headset: bool,
    /// the running duplex path records from the headset's mic
    headset_is: bool,
    /// the board's codec is on SLIMbus (the OnePlus 6T; the daemon sets it from the kernel's probe): the earpiece
    /// and mic are SLIMBUS_0_RX/TX, no TDM clocks or slot maps; the loudspeaker is QUAT MI2S
    pub slim: bool,
    /// the call's Speaker button (the daemon sets it): on the 6T the speaker is another port, so a change restarts
    /// the call's path there
    pub speaker: bool,
    /// the running path plays on the 6T's loudspeaker (not its earpiece)
    speaker_is: bool,
}

impl Audio {
    /// A transport refusal is known-unsent: retry this command, never advance it.
    pub fn send_refused(&mut self) {
        self.waiting = None;
    }
    pub fn failed_hard(&self) -> bool {
        self.broken
    }
    /// Live board controls can stop the codecs on an I/O failure. The old APR
    /// sessions must not remain reported as running; only processor recovery clears this.
    pub fn codec_fault(&mut self) {
        self.broken = true;
        self.failures = self.failures.saturating_add(1);
    }

    pub fn running(&self) -> bool {
        self.is != Mode::Off && self.idle() && !self.broken
    }

    /// Off alone includes an in-flight teardown. Only this predicate permits retaining the DSP.
    pub fn quiescent(&self) -> bool {
        self.is == Mode::Off && self.idle() && !self.broken && !self.release
    }
    pub fn publish_done(&mut self, result: Result<u32, i32>) {
        if self.queue.get(self.at) != Some(&Cmd::Publish) {
            return;
        }
        match result {
            Ok(ticket) => {
                self.ticket = ticket;
                self.waiting = None;
                self.at += 1;
            }
            Err(_) => {
                self.broken = true;
                self.failures += 1;
            }
        }
    }

    /// Media: a free period slot to fill now (media runs and is staying), else None.
    pub fn media_slot(&self) -> Option<usize> {
        if !self.streaming() {
            return None;
        }
        self.slots.iter().position(Option::is_none)
    }

    /// The port media plays on: the jack's while headphones are in (Ring and calls stay on the TDM amps).
    fn out(&self) -> (u16, u16, u32) {
        if matches!(self.is, Mode::Media | Mode::Duplex) && self.jack_is {
            HPH
        } else {
            self.spk()
        }
    }

    /// The board's speaker-side port (the Pixel's amps on TDM; the 6T's earpiece on SLIMbus) and its mic port
    fn spk(&self) -> (u16, u16, u32) {
        match (self.slim, self.speaker_is) {
            (false, _) => SPK,
            (true, false) => SLIM_RX,
            (true, true) => QUAT,
        }
    }

    /// The running path plays on the 6T's loudspeaker: its PCM must be capped (no amp protection, OP12e)
    pub fn speaker_capped(&self) -> bool {
        self.slim && self.speaker_is
    }

    /// The 6T's route for the kernel (HAL Audio op 1): 1 the loudspeaker (else the earpiece), | 0x100 the mic's path
    /// too (a call, the test, recording); None on other boards
    pub fn slim_route(&self) -> Option<u32> {
        self.slim.then_some({
            self.speaker_is as u32
                | if matches!(self.is, Mode::Call | Mode::Test | Mode::Duplex) {
                    0x100
                } else {
                    0
                }
        })
    }
    fn mic(&self) -> (u16, u16, u32) {
        if self.slim { SLIM_TX } else { MIC }
    }

    /// A port's set-up before its start: the TDM clock, config and slot map, or the SLIMbus config
    fn port_up(&self, p: (u16, u16, u32), with_clock: bool) -> Vec<Cmd> {
        use Cmd::*;
        if p == QUAT {
            return alloc::vec![ClockHz(p, I2S_BCLK_HZ, true), I2sConfig(p), Port(p, true)];
        }
        if self.slim {
            let ch = if p == SLIM_TX { SLIM_TX_CH } else { SLIM_RX_CH };
            return alloc::vec![SlimConfig(p, ch), Port(p, true)];
        }
        let mut q = Vec::new();
        if with_clock {
            q.push(Clock(p));
        }
        q.extend([TdmConfig(p), SlotMap(p), Port(p, true)]);
        q
    }

    /// The port recordings come from: the headset's mic while the running duplex path uses it, else the DMIC.
    fn mic_port(&self) -> (u16, u16, u32) {
        if self.headset_is { HSMIC } else { self.mic() }
    }

    /// The running duplex path records from the headset's mic.
    pub fn headset_is(&self) -> bool {
        self.headset_is && self.is == Mode::Duplex
    }

    /// The running media path plays on the jack.
    pub fn jack_is(&self) -> bool {
        self.jack_is && matches!(self.is, Mode::Media | Mode::Duplex)
    }

    /// Media (or media and recording) runs and is staying.
    fn streaming(&self) -> bool {
        matches!(self.is, Mode::Media | Mode::Duplex)
            && self.want == self.is
            && self.jack == self.jack_is
            && (self.is != Mode::Duplex || (self.jack && self.headset) == self.headset_is)
            && self.idle()
            && !self.broken
    }

    /// Recording: a free read buffer to hand the ADSP now, else None.
    pub fn rec_slot(&self) -> Option<usize> {
        if self.is != Mode::Duplex || !self.streaming() {
            return None;
        }
        self.rec.iter().position(Option::is_none)
    }

    /// Where a read buffer is in the region.
    pub fn rec_offset(slot: usize) -> u32 {
        REC_OFFSET + (slot * MEDIA_PERIOD) as u32
    }

    pub fn rec_in_flight(&self) -> usize {
        self.rec.iter().flatten().count()
    }

    /// The daemon published read buffer `slot` (ticket, generation): the ASM READ to send.
    pub fn rec_read(&mut self, slot: usize, ticket: u32, generation: u32) -> Vec<u8> {
        self.rec[slot] = Some((ticket, generation));
        let mut v = Vec::new();
        for w in [
            self.pcm_phys + Self::rec_offset(slot),
            ASM_SID,
            self.map_handle,
            MEDIA_PERIOD as u32,
            ticket,
        ] {
            v.extend_from_slice(&w.to_le_bytes());
        }
        packet(SVC_ASM, REC_PORT, REC_PORT, ticket, ASM_READ, &v)
    }

    /// The daemon could not send a READ: the buffer is not the ADSP's.
    pub fn rec_unsent(&mut self, slot: usize) {
        if let Some((t, g)) = self.rec[slot].take() {
            self.releases.push((t, g));
        }
    }

    /// Buffers the ADSP filled: (slot, ticket, generation, bytes). Release each ticket, then copy the bytes out.
    pub fn take_recorded(&mut self) -> Vec<(usize, u32, u32, u32)> {
        core::mem::take(&mut self.recorded)
    }

    /// An error answer to one of our READs or WRITEs (by its token): release that buffer. False if it is not one.
    fn stream_refused(&mut self, r: &Rsp) -> bool {
        let Some((op, status)) = r.result() else {
            return false;
        };
        if status == 0 || !matches!(op, ASM_READ | ASM_WRITE) {
            return false;
        }
        if op == ASM_READ
            && let Some(i) =
                (0..MEDIA_SLOTS).find(|&i| self.rec[i].is_some_and(|(t, _)| t == r.token))
        {
            let (t, g) = self.rec[i].take().unwrap();
            self.recorded.push((i, t, g, 0));
            return self.unmatched_log_left();
        }
        if op == ASM_WRITE
            && let Some(i) =
                (0..MEDIA_SLOTS).find(|&i| self.slots[i].is_some_and(|(t, _)| t == r.token))
        {
            self.releases.push(self.slots[i].take().unwrap());
            return self.unmatched_log_left();
        }
        false
    }

    /// Whether a refused buffer should also be logged (the first few): false = logged below by the caller.
    fn unmatched_log_left(&self) -> bool {
        self.unmatched >= 20
    }

    /// A READ_DONE for one of the read buffers: {status, address (2 words), handle, size, offset, ...}.
    fn read_done(&mut self, r: &Rsp) -> bool {
        let word = |i: usize| {
            r.payload
                .get(i..i + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        let (Some(status), Some(addr), Some(high), Some(size), Some(off)) =
            (word(0), word(4), word(8), word(16), word(20))
        else {
            return false;
        };
        if high != ASM_SID {
            return false;
        }
        let Some(i) = (0..MEDIA_SLOTS).find(|&i| {
            self.pcm_phys + Self::rec_offset(i) == addr
                && self.rec[i].is_some_and(|(t, _)| t == r.token)
        }) else {
            return false;
        };
        let (t, g) = self.rec[i].take().unwrap();
        // a failed or odd read gives nothing; the buffer is released either way
        let n = if status == 0 && off == 0 {
            size.min(MEDIA_PERIOD as u32)
        } else {
            0
        };
        self.recorded.push((i, t, g, n));
        true
    }

    /// Where a period slot is in the region.
    pub fn media_offset(slot: usize) -> u32 {
        MEDIA_OFFSET + (slot * MEDIA_STRIDE) as u32
    }

    /// The running media stream's channels: stereo on the jack (its COPP is FL FR), else mono (the loudspeaker
    /// amps and the earpiece play one slot; the ringtone).
    pub fn media_channels(&self) -> usize {
        if self.jack_is() { 2 } else { 1 }
    }

    /// One media period's bytes: 20 ms of [`Self::media_channels`].
    pub fn media_period(&self) -> usize {
        MEDIA_PERIOD * self.media_channels()
    }

    pub fn media_in_flight(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    /// The daemon copied a period into `slot` and published it (ticket, generation): the ASM WRITE to send.
    pub fn media_write(&mut self, slot: usize, ticket: u32, generation: u32) -> Vec<u8> {
        self.slots[slot] = Some((ticket, generation));
        let mut v = Vec::new();
        for w in [
            self.pcm_phys + Self::media_offset(slot),
            ASM_SID,
            self.map_handle,
            self.media_period() as u32,
            ticket,
            0,
            0,
            0,
        ] {
            v.extend_from_slice(&w.to_le_bytes());
        }
        packet(SVC_ASM, RING_PORT, RING_PORT, ticket, ASM_WRITE, &v)
    }

    /// The daemon could not send a media WRITE: the period is not the ADSP's, release it.
    pub fn media_unsent(&mut self, slot: usize) {
        if let Some(t) = self.slots[slot].take() {
            self.releases.push(t);
        }
    }

    /// A WRITE_DONE for one of the media periods (its address and ticket): released. False if it is not one.
    fn media_written(&mut self, r: &Rsp) -> bool {
        let word = |i: usize| {
            r.payload
                .get(i..i + 4)
                .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        let (Some(addr), Some(high)) = (word(0), word(4)) else {
            return false;
        };
        if high != ASM_SID {
            return false;
        }
        let Some(i) = (0..MEDIA_SLOTS).find(|&i| {
            self.pcm_phys + Self::media_offset(i) == addr
                && self.slots[i].is_some_and(|(t, _)| t == r.token)
        }) else {
            return false;
        };
        self.releases.push(self.slots[i].take().unwrap());
        true
    }

    pub fn set(&mut self, want: Mode) {
        self.want = want;
    }

    /// The mode asked for.
    pub fn wanted(&self) -> Mode {
        self.want
    }

    /// The mode running (or being started); Off while stopping.
    pub fn is(&self) -> Mode {
        self.is
    }

    /// Queue the start of `m`: a call in the order of Linux's working call (C6 capture 2026-11-09: the mic's clock
    /// and port, the speaker's clock, the voice sessions and START_VOICE, then the speaker's port, then the codecs:
    /// the amps' PLL locks to the speaker port's bit clock); the test with both ports, the codecs, then the loopback.
    fn begin(&mut self, m: Mode) {
        use Cmd::*;
        // the 6T: a call plays where its Speaker button says, everything else on the loudspeaker
        self.speaker_is = self.slim && (m != Mode::Call || self.speaker);
        // the mic's port, then the speaker's clock early (the Pixel's amps lock to it); the speaker's port last
        let (mic, spk_port) = (self.mic(), self.spk());
        let mut ports = self.port_up(mic, true);
        let mut spk = Vec::new();
        if self.slim {
            spk = self.port_up(spk_port, false);
        } else {
            ports.push(Clock(SPK));
            spk.extend([TdmConfig(SPK), SlotMap(SPK), Port(SPK, true)]);
        }
        spk.push(Codecs(true));
        let mut q = alloc::vec![CoreReady];
        q.extend(ports);
        match m {
            Mode::Call => {
                q.extend([
                    MvmCreate,
                    DualControl,
                    CvpCreate,
                    CvpParam(false, false),
                    CvpParam(true, false),
                    CvpParam(false, true),
                    CvpParam(true, true),
                    TopologyCommit,
                    CvpEnable(true),
                    Attach(true),
                    Voice(true),
                ]);
                q.extend(spk.iter().cloned());
            }
            Mode::Test => {
                q.extend(spk.iter().cloned());
                q.push(Loopback(true));
            }
            Mode::Ring => {
                q = alloc::vec![CoreReady];
                q.extend(self.port_up(spk_port, true));
                q.extend([
                    AsmMap,
                    AsmOpen,
                    AsmFormat,
                    AdmOpen,
                    AdmRoute,
                    Codecs(true),
                    AsmRun,
                    Publish,
                    AsmWrite,
                ]);
                if self.pcm_phys == 0 {
                    self.broken = true;
                }
            }
            Mode::Media | Mode::Duplex => {
                q = alloc::vec![CoreReady];
                self.jack_is = self.jack;
                self.headset_is = m == Mode::Duplex && self.jack && self.headset;
                if self.headset_is {
                    // the headset's mic: the codec's MCLK, its I2S port (the jack's output below shares the MCLK)
                    q.extend([
                        ClockHz(MCLK, MCLK_HZ, true),
                        ClockHz(HSMIC, I2S_BCLK_HZ, true),
                        I2sConfig(HSMIC),
                        Port(HSMIC, true),
                    ]);
                } else if m == Mode::Duplex {
                    // the mic's port first, as a call
                    q.extend(self.port_up(mic, true));
                }
                if self.jack {
                    if !self.headset_is {
                        q.push(ClockHz(MCLK, MCLK_HZ, true));
                    }
                    q.extend([
                        ClockHz(HPH, I2S_BCLK_HZ, true),
                        I2sConfig(HPH),
                        Port(HPH, true),
                    ]);
                } else {
                    q.extend(self.port_up(spk_port, true));
                }
                q.extend([AsmMap, AsmOpen, AsmFormat, AdmOpen, AdmRoute]);
                if m == Mode::Duplex {
                    q.extend([AsmOpenRead, AsmEncCfg, AdmOpenTx, AdmRouteTx]);
                }
                q.extend([Codecs(true), AsmRun]);
                if m == Mode::Duplex {
                    q.push(AsmRunRead);
                }
                if self.pcm_phys == 0 {
                    self.broken = true;
                }
            }
            Mode::Off => q.clear(),
        }
        self.queue = q;
        self.reset_queue();
        self.core_tries = 0;
        self.is = m;
    }

    /// Queue the stop of what runs: a call as Linux (the codecs, the mic's port, voice off, the speaker's port, the
    /// sessions destroyed MVM then CVP); the test in reverse. The clocks stay on (Linux never turns them off).
    fn end(&mut self) {
        use Cmd::*;
        let mut q = alloc::vec![];
        match self.is {
            Mode::Call => {
                q.extend([
                    Codecs(false),
                    Port(self.mic(), false),
                    Voice(false),
                    Attach(false),
                    CvpEnable(false),
                    Port(self.spk(), false),
                ]);
                if self.mvm != 0 {
                    q.push(Destroy(SVC_MVM));
                }
                if self.cvp != 0 {
                    q.push(Destroy(SVC_CVP));
                }
            }
            // the loopback's destination first: with the mic's port stopped first, the speaker port's stop was never
            // answered and the ADSP's AFE stopped answering (C6 2026-11-09)
            Mode::Test => q.extend([
                Loopback(false),
                Codecs(false),
                Port(self.spk(), false),
                Port(self.mic(), false),
            ]),
            Mode::Media | Mode::Duplex => {
                let duplex = self.is == Mode::Duplex;
                q.push(AsmPause);
                if duplex {
                    q.push(AsmPauseRead);
                }
                q.push(AsmClose);
                if duplex {
                    q.push(AsmCloseRead);
                }
                q.extend([AsmUnmap, AdmClose]);
                if duplex {
                    q.push(AdmCloseTx);
                }
                q.push(Codecs(false));
                if self.jack_is {
                    q.extend([Port(HPH, false), ClockHz(HPH, I2S_BCLK_HZ, false)]);
                } else {
                    q.push(Port(self.spk(), false));
                }
                if duplex {
                    q.push(Port(self.mic_port(), false));
                    if self.headset_is {
                        q.push(ClockHz(HSMIC, I2S_BCLK_HZ, false));
                    }
                }
                if self.jack_is {
                    q.push(ClockHz(MCLK, MCLK_HZ, false)); // last: both jack ports run from it
                }
            }
            Mode::Ring => q.extend([
                AsmPause,
                AsmClose,
                AsmUnmap,
                AdmClose,
                Codecs(false),
                Port(self.spk(), false),
            ]),
            Mode::Off => {}
        }
        // the 6T's loudspeaker port: its bit clock goes off after the port (Linux sdm845.c's order)
        if let Some(k) = q.iter().position(|c| *c == Port(QUAT, false)) {
            q.insert(k + 1, ClockHz(QUAT, I2S_BCLK_HZ, false));
        }
        self.queue = q;
        self.reset_queue();
        self.is = Mode::Off;
    }

    fn reset_queue(&mut self) {
        self.at = 0;
        self.waiting = None;
        self.failures = 0;
    }

    pub fn idle(&self) -> bool {
        self.at >= self.queue.len() && self.waiting.is_none()
    }

    fn packet(&self, c: Cmd) -> Vec<u8> {
        use Cmd::*;
        match c {
            CoreReady => packet(SVC_CORE, 0, 0, 0, CORE_GET_STATE, &[]),
            Clock(p) => afe_clock(p, true),
            TdmConfig(p) => afe_tdm_config(p),
            SlotMap(p) => afe_slot_map(p),
            Port(p, on) => afe_start(p, on),
            MvmCreate => mvm_create(),
            DualControl => voice(SVC_MVM, self.mvm, MVM_DUAL_CONTROL, &[1]),
            CvpCreate => cvp_create(self.mic().1, self.spk().1),
            CvpParam(tx, media) => cvp_param(
                self.cvp,
                tx,
                media,
                self.mic().1,
                self.spk().1,
                self.slim && !self.speaker_is,
            ),
            TopologyCommit => voice(SVC_CVP, self.cvp, CVP_TOPOLOGY_COMMIT, &[]),
            CvpEnable(on) => voice(
                SVC_CVP,
                self.cvp,
                if on { CVP_ENABLE } else { CVP_DISABLE },
                &[],
            ),
            Attach(on) => voice(
                SVC_MVM,
                self.mvm,
                if on { MVM_ATTACH } else { MVM_DETACH },
                &self.cvp.to_le_bytes(),
            ),
            Voice(on) => voice(
                SVC_MVM,
                self.mvm,
                if on { MVM_START } else { MVM_STOP },
                &[],
            ),
            Destroy(svc) => voice(
                svc,
                if svc == SVC_MVM { self.mvm } else { self.cvp },
                DESTROY_SESSION,
                &[],
            ),
            Loopback(on) => afe_loopback(on, self.mic(), self.spk()),
            SlimConfig(p, ch) => afe_slim_config(p, ch),
            AsmMap => {
                let mut v = Vec::new();
                v.extend_from_slice(&3u16.to_le_bytes());
                v.extend_from_slice(&1u16.to_le_bytes());
                for w in [0, self.pcm_phys, ASM_SID, RING_REGION] {
                    v.extend_from_slice(&w.to_le_bytes());
                }
                packet(SVC_ASM, 0, 0, 0x100, ASM_MAP, &v)
            }
            AsmOpen => {
                let mut v = Vec::new();
                v.extend_from_slice(&0u32.to_le_bytes());
                v.extend_from_slice(&0u16.to_le_bytes());
                v.extend_from_slice(&16u16.to_le_bytes());
                for w in [0x10c68u32, 0x10da5] {
                    v.extend_from_slice(&w.to_le_bytes());
                }
                packet(SVC_ASM, RING_PORT, RING_PORT, 1, ASM_OPEN, &v)
            }
            AsmFormat => {
                // PCM v2: mono FC, or FL FR on the jack (WB7e: the stereo COPP plays both channels as they are)
                let (ch, map): (u16, [u8; 8]) = if self.media_channels() == 2 {
                    (2, [1, 2, 0, 0, 0, 0, 0, 0])
                } else {
                    (1, [3, 0, 0, 0, 0, 0, 0, 0])
                };
                let mut v = Vec::new();
                v.extend_from_slice(&20u32.to_le_bytes());
                v.extend_from_slice(&ch.to_le_bytes());
                v.extend_from_slice(&16u16.to_le_bytes());
                v.extend_from_slice(&48_000u32.to_le_bytes());
                v.extend_from_slice(&1u16.to_le_bytes());
                v.extend_from_slice(&0u16.to_le_bytes());
                v.extend_from_slice(&map);
                packet(SVC_ASM, RING_PORT, RING_PORT, 1, ASM_FMT, &v)
            }
            AdmOpen => {
                let out = self.out();
                // the jack's port is stereo: the COPP takes FL and FR (the stream is stereo there too, AsmFormat)
                let (ch, map): (u16, [u8; 8]) = if out == HPH {
                    (2, [1, 2, 0, 0, 0, 0, 0, 0])
                } else {
                    (1, [3, 0, 0, 0, 0, 0, 0, 0])
                };
                let mut v = Vec::new();
                for h in [0u16, 1, out.1, 0] {
                    v.extend_from_slice(&h.to_le_bytes());
                }
                v.extend_from_slice(&0x10312u32.to_le_bytes()); // ADM NULL_COPP_TOPOLOGY (no effects)
                v.extend_from_slice(&ch.to_le_bytes());
                v.extend_from_slice(&16u16.to_le_bytes());
                v.extend_from_slice(&48_000u32.to_le_bytes());
                v.extend_from_slice(&map);
                packet(SVC_ADM, out.1, out.1, u32::from(out.0) << 16, ADM_OPEN, &v)
            }
            AdmRoute => {
                let mut v = Vec::new();
                for w in [0u32, 1] {
                    v.extend_from_slice(&w.to_le_bytes());
                }
                for h in [1u16, 1, self.copp, 0] {
                    v.extend_from_slice(&h.to_le_bytes());
                }
                packet(SVC_ADM, 0, 0, 0, ADM_ROUTE, &v)
            }
            AsmRun => packet(SVC_ASM, RING_PORT, RING_PORT, 1, ASM_RUN, &[0; 12]),
            AsmWrite => {
                let mut v = Vec::new();
                for w in [
                    self.pcm_phys,
                    ASM_SID,
                    self.map_handle,
                    RING_BYTES as u32,
                    self.ticket,
                    0,
                    0,
                    0,
                ] {
                    v.extend_from_slice(&w.to_le_bytes());
                }
                packet(SVC_ASM, RING_PORT, RING_PORT, self.ticket, ASM_WRITE, &v)
            }
            AsmPause => packet(SVC_ASM, RING_PORT, RING_PORT, 1, ASM_PAUSE, &[]),
            AsmClose => packet(SVC_ASM, RING_PORT, RING_PORT, 1, ASM_CLOSE, &[]),
            AsmUnmap => packet(
                SVC_ASM,
                0,
                0,
                0x100,
                ASM_UNMAP,
                &self.map_handle.to_le_bytes(),
            ),
            AdmClose => packet(
                SVC_ADM,
                self.out().1,
                self.copp,
                u32::from(self.out().0) << 16,
                ADM_CLOSE,
                &[],
            ),
            AsmOpenRead => {
                let mut v = Vec::new();
                // mode 0 (legacy session), from the device matrix, no pre-processing, PCM v2, 16 bits
                for w in [0u32, 0, 0x10c68, 0x10da5] {
                    v.extend_from_slice(&w.to_le_bytes());
                }
                v.extend_from_slice(&16u16.to_le_bytes());
                v.extend_from_slice(&0u16.to_le_bytes());
                packet(SVC_ASM, REC_PORT, REC_PORT, 2, ASM_OPEN_READ, &v)
            }
            AsmEncCfg => {
                let mut v = Vec::new();
                // {param id, size 28}, {frames per buffer 1, block size 20}, 1 channel, 16 bits, 48 kHz, signed, FC
                for w in [ASM_ENC_CFG_PCM, 28, 1, 20] {
                    v.extend_from_slice(&w.to_le_bytes());
                }
                v.extend_from_slice(&1u16.to_le_bytes());
                v.extend_from_slice(&16u16.to_le_bytes());
                v.extend_from_slice(&48_000u32.to_le_bytes());
                v.extend_from_slice(&1u16.to_le_bytes());
                v.extend_from_slice(&0u16.to_le_bytes());
                v.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 0]);
                packet(SVC_ASM, REC_PORT, REC_PORT, 2, ASM_ENCDEC, &v)
            }
            AdmOpenTx => {
                let mut v = Vec::new();
                // mode 2 = TX path, record
                let mic = self.mic_port();
                for h in [0u16, 2, mic.1, 0] {
                    v.extend_from_slice(&h.to_le_bytes());
                }
                v.extend_from_slice(&0x10312u32.to_le_bytes()); // ADM NULL_COPP_TOPOLOGY
                v.extend_from_slice(&1u16.to_le_bytes());
                v.extend_from_slice(&16u16.to_le_bytes());
                v.extend_from_slice(&48_000u32.to_le_bytes());
                v.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 0]);
                packet(SVC_ADM, mic.1, mic.1, u32::from(mic.0) << 16, ADM_OPEN, &v)
            }
            AdmRouteTx => {
                let mut v = Vec::new();
                // the TX matrix (1): session 2 from this COPP
                for w in [1u32, 1] {
                    v.extend_from_slice(&w.to_le_bytes());
                }
                for h in [2u16, 1, self.copp_tx, 0] {
                    v.extend_from_slice(&h.to_le_bytes());
                }
                packet(SVC_ADM, 0, 0, 0, ADM_ROUTE, &v)
            }
            AsmRunRead => packet(SVC_ASM, REC_PORT, REC_PORT, 2, ASM_RUN, &[0; 12]),
            AsmPauseRead => packet(SVC_ASM, REC_PORT, REC_PORT, 2, ASM_PAUSE, &[]),
            AsmCloseRead => packet(SVC_ASM, REC_PORT, REC_PORT, 2, ASM_CLOSE, &[]),
            AdmCloseTx => packet(
                SVC_ADM,
                self.mic_port().1,
                self.copp_tx,
                u32::from(self.mic_port().0) << 16,
                ADM_CLOSE,
                &[],
            ),
            ClockHz(p, hz, on) => afe_clock_hz(p, hz, on),
            I2sConfig(p) if p == QUAT => afe_i2s_config_line(p, 2),
            I2sConfig(p) => afe_i2s_config(p),
            Codecs(_) | Publish => Vec::new(),
        }
    }

    /// The next thing to do at `now` (ms); `log` hears about failures and timeouts.
    pub fn poll(&mut self, now: u64, log: &mut dyn FnMut(core::fmt::Arguments)) -> Out {
        if self.release {
            self.release = false;
            return Out::Complete(self.ticket, self.pcm_generation);
        }
        if let Some((t, g)) = self.releases.pop() {
            return Out::Complete(t, g);
        }
        if self.broken {
            return Out::Nothing;
        }
        if let Some((op, t)) = self.waiting {
            if now.saturating_sub(t) < ACK_TIMEOUT_MS {
                return Out::Nothing;
            }
            log(format_args!("apr: no answer to {:#x}", op));
            self.failed(log);
            if self.broken {
                return Out::Nothing;
            }
        }
        // headphones in or out while media runs: stop it, and it starts again on the other port
        let replug = matches!(self.is, Mode::Media | Mode::Duplex) && self.jack != self.jack_is
            || self.is == Mode::Duplex && (self.jack && self.headset) != self.headset_is
            || self.slim && self.is == Mode::Call && self.speaker != self.speaker_is;
        if self.idle() && (self.want != self.is || replug) {
            if self.is == Mode::Off {
                log(format_args!("apr: starting {:?}", self.want));
                self.begin(self.want);
            } else if matches!(self.is, Mode::Media | Mode::Duplex)
                && self.media_in_flight() + self.rec_in_flight() > 0
                && now.saturating_sub(*self.drain_since.get_or_insert(now)) < MEDIA_DRAIN_MS
            {
                return Out::Nothing; // the periods in flight play out first
            } else {
                if self.media_in_flight() + self.rec_in_flight() > 0 {
                    log(format_args!(
                        "apr: {} media periods not given back; closing anyway (they stay unusable)",
                        self.media_in_flight() + self.rec_in_flight()
                    ));
                }
                self.drain_since = None;
                log(format_args!("apr: stopping {:?}", self.is));
                self.end();
            }
        }
        if self.idle() && self.is == Mode::Ring && self.want == Mode::Ring {
            self.queue = alloc::vec![Cmd::Publish, Cmd::AsmWrite];
            self.at = 0;
        }
        let Some(&c) = self.queue.get(self.at) else {
            return Out::Nothing;
        };
        if c == Cmd::Publish {
            self.waiting = Some((0, now));
            return Out::Publish;
        }
        if let Cmd::Codecs(on) = c {
            self.waiting = Some((0, now));
            return Out::Codecs(on);
        }
        let p = self.packet(c);
        self.last_token = u32::from_le_bytes(p[12..16].try_into().unwrap());
        self.waiting = Some((u32::from_le_bytes([p[16], p[17], p[18], p[19]]), now));
        if c != Cmd::AsmWrite {
            log(format_args!(
                "apr: send {:?} opcode {:#x} token {:#x}",
                c,
                self.waiting.unwrap().0,
                self.last_token
            ));
        }
        Out::Send(p)
    }

    /// The daemon powered (or stopped) the codecs: on with the sequence.
    pub fn codecs_done(&mut self, ok: bool, log: &mut dyn FnMut(core::fmt::Arguments)) {
        if matches!(self.waiting, Some((0, _))) {
            self.waiting = None;
            if !ok {
                log(format_args!("apr: codecs failed; recovery required"));
                self.failures += 1;
                self.broken = true;
                return;
            }
            self.at += 1;
        }
    }

    /// A failed or unanswered command: a session create ends the sequence (nothing to address), else on.
    fn failed(&mut self, log: &mut dyn FnMut(core::fmt::Arguments)) {
        self.failures += 1;
        self.waiting = None;
        match self.queue.get(self.at) {
            Some(Cmd::MvmCreate) | Some(Cmd::CvpCreate) => {
                log(format_args!("apr: no voice session; stopping the sequence"));
                self.at = self.queue.len();
                self.broken = true;
            }
            Some(Cmd::CoreReady) if self.core_tries < CORE_TRIES => self.core_tries += 1, // again next poll
            _ => {
                self.broken = true;
                log(format_args!(
                    "apr: uncertain audio state; recovery required"
                ));
            }
        }
    }

    /// One packet from the ADSP's APR channel.
    pub fn handle(&mut self, packet: &[u8], log: &mut dyn FnMut(core::fmt::Arguments)) {
        let Some(r) = Rsp::parse(packet) else {
            log(format_args!("apr: bad packet ({} bytes)", packet.len()));
            return;
        };
        if r.svc == SVC_ASM && r.opcode == ASM_WRITTEN && self.media_written(&r) {
            return;
        }
        if r.svc == SVC_ASM && r.opcode == ASM_READ_DONE && self.read_done(&r) {
            return;
        }
        // a READ or WRITE the ADSP refused: its buffer is given back now (as 0 bytes), never left the ADSP's
        if r.svc == SVC_ASM && self.stream_refused(&r) {
            return;
        }
        // what the streams did not take: read events, errors for a READ or WRITE (they are not queue commands)
        if r.svc == SVC_ASM
            && (r.opcode == ASM_READ_DONE
                || r.result()
                    .is_some_and(|(o, s)| s != 0 && matches!(o, ASM_READ | ASM_WRITE)))
            && self.unmatched < 20
        {
            self.unmatched += 1;
            let w = |i: usize| {
                r.payload
                    .get(i..i + 4)
                    .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
            };
            log(format_args!(
                "apr: unmatched ASM {:#x} port {:#x} token {:#x}: {:#x} {:#x} {:#x} {:#x} {:#x} {:#x}",
                r.opcode,
                r.src_port,
                r.token,
                w(0),
                w(4),
                w(8),
                w(12),
                w(16),
                w(20)
            ));
        }
        let Some((op, _)) = self.waiting else {
            return; // an event, or a late answer
        };
        let current = self.queue.get(self.at).copied();
        if matches!(
            current,
            Some(
                Cmd::AsmMap
                    | Cmd::AsmOpen
                    | Cmd::AsmFormat
                    | Cmd::AdmOpen
                    | Cmd::AdmRoute
                    | Cmd::AsmRun
                    | Cmd::AsmWrite
                    | Cmd::AsmPause
                    | Cmd::AsmClose
                    | Cmd::AsmUnmap
                    | Cmd::AdmClose
                    | Cmd::AsmOpenRead
                    | Cmd::AsmEncCfg
                    | Cmd::AdmOpenTx
                    | Cmd::AdmRouteTx
                    | Cmd::AsmRunRead
                    | Cmd::AsmPauseRead
                    | Cmd::AsmCloseRead
                    | Cmd::AdmCloseTx
            )
        ) {
            let expected = if matches!(
                current,
                Some(
                    Cmd::AdmOpen
                        | Cmd::AdmRoute
                        | Cmd::AdmClose
                        | Cmd::AdmOpenTx
                        | Cmd::AdmRouteTx
                        | Cmd::AdmCloseTx
                )
            ) {
                SVC_ADM
            } else {
                SVC_ASM
            };
            if r.svc != expected || r.token != self.last_token {
                return;
            }
            if current == Some(Cmd::AsmMap) && r.opcode == ASM_MAP_RSP {
                self.map_handle = r
                    .payload
                    .get(..4)
                    .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
                    .unwrap_or(0);
                if self.map_handle == 0 {
                    self.failed(log);
                } else {
                    self.waiting = None;
                    self.at += 1;
                }
                return;
            }
            if matches!(current, Some(Cmd::AdmOpen | Cmd::AdmOpenTx)) && r.opcode == ADM_OPEN_RSP {
                let status = r
                    .payload
                    .get(..4)
                    .map(|b| u32::from_le_bytes(b.try_into().unwrap()));
                let copp = r
                    .payload
                    .get(4..6)
                    .map(|b| u16::from_le_bytes(b.try_into().unwrap()));
                if status != Some(0) || copp.is_none_or(|c| c == 255) {
                    self.failed(log);
                } else {
                    if current == Some(Cmd::AdmOpen) {
                        self.copp = copp.unwrap();
                    } else {
                        self.copp_tx = copp.unwrap();
                    }
                    self.waiting = None;
                    self.at += 1;
                }
                return;
            }
            if current == Some(Cmd::AsmWrite) && r.opcode == ASM_WRITTEN {
                let addr = r
                    .payload
                    .get(..4)
                    .map(|b| u32::from_le_bytes(b.try_into().unwrap()));
                let high = r
                    .payload
                    .get(4..8)
                    .map(|b| u32::from_le_bytes(b.try_into().unwrap()));
                if addr != Some(self.pcm_phys) || high != Some(ASM_SID) {
                    self.failed(log);
                    return;
                }
                self.release = true;
                self.waiting = None;
                self.at += 1;
                return;
            }
            // MAP/OPEN return handles in dedicated replies; basic success is not completion.
            if matches!(
                current,
                Some(Cmd::AsmMap | Cmd::AdmOpen | Cmd::AdmOpenTx | Cmd::AsmWrite)
            ) && r.result().is_some_and(|(_, s)| s == 0)
            {
                return;
            }
        }
        if current == Some(Cmd::CoreReady) {
            let state = r
                .payload
                .get(..4)
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
            match (r.opcode, r.result()) {
                (CORE_GET_STATE_RSP, _) if state.unwrap_or(0) != 0 => {}
                (CORE_GET_STATE_RSP, _) => {
                    self.waiting = None; // not ready yet: ask again
                    self.core_tries += 1;
                    if self.core_tries >= CORE_TRIES {
                        log(format_args!(
                            "apr: the ADSP's core never got ready; going on"
                        ));
                        self.broken = true;
                    }
                    return;
                }
                (_, Some((o, 3))) if o == CORE_GET_STATE => {} // unsupported: ready (as Linux)
                _ => return,
            }
            self.waiting = None;
            self.at += 1;
            return;
        }
        let Some((acked, status)) = r.result() else {
            return;
        };
        if acked != op {
            return;
        }
        if status != 0 {
            log(format_args!("apr: {:?} -> status {}", current, status));
            self.failed(log);
            return;
        }
        log(format_args!(
            "apr: {:?} ok",
            current.unwrap_or(Cmd::CoreReady)
        ));
        match current {
            Some(Cmd::MvmCreate) => self.mvm = r.src_port,
            Some(Cmd::CvpCreate) => self.cvp = r.src_port,
            Some(Cmd::Destroy(SVC_MVM)) => self.mvm = 0,
            Some(Cmd::Destroy(_)) => self.cvp = 0,
            _ => {}
        }
        self.waiting = None;
        self.at += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    // the bytes C1's Linux sent in a working call (APR kprobe capture, C6 2026-11-09; zeros where it left stack garbage)
    #[test]
    fn afe_packets_match_c1() {
        assert_eq!(
            afe_clock(SPK, true),
            hex(
                "50 02 44 00 04 05 00 00 04 04 00 00 28 00 00 00 f3 00 01 00 20 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 8f 02 01 00 90 02 01 00 14 00 00 00 01 00 00 00 02 02 00 00 00 c0 5d 00 04 00 00 00 \
                 01 00 00 00"
            )
        );
        assert_eq!(
            afe_tdm_config(SPK),
            hex(
                "50 02 54 00 04 05 00 00 04 04 00 00 28 00 00 00 ef 00 01 00 10 90 30 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 0c 02 01 00 9d 02 01 00 24 00 00 00 01 00 00 00 02 00 00 00 80 bb 00 00 10 00 00 00 \
                 00 00 00 00 01 00 08 00 00 00 00 00 01 00 10 00 03 00 00 00"
            )
        );
        assert_eq!(
            afe_slot_map(MIC),
            hex(
                "50 02 4c 00 04 05 00 00 04 04 00 00 19 00 00 00 ef 00 01 00 01 90 28 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 8a 02 01 00 97 02 01 00 1c 00 00 00 01 00 00 00 02 00 10 00 00 00 00 00 00 00 04 00 \
                 ff ff ff ff ff ff ff ff ff ff ff ff"
            )
        );
        assert_eq!(
            afe_start(MIC, true),
            hex("50 02 18 00 04 05 00 00 04 04 00 00 19 00 00 00 e5 00 01 00 01 90 00 00")
        );
    }

    #[test]
    fn voice_packets_match_c1() {
        assert_eq!(
            mvm_create(),
            hex(
                "50 02 28 00 09 05 06 00 09 04 00 00 00 00 00 00 ff 10 01 00 31 31 43 30 35 30 30 30 00 00 00 00 \
                 00 00 00 00 00 00 00 00"
            )
        );
        assert_eq!(
            cvp_create(MIC.1, SPK.1),
            hex(
                "50 02 40 00 0b 05 06 00 0b 04 00 00 00 00 00 00 69 31 01 00 02 00 01 90 71 0f 01 00 10 90 77 0f \
                 01 00 5e 13 01 00 7c 0f 01 00 ff ff 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00"
            )
        );
        assert_eq!(
            cvp_param(0xbbbb, false, true, MIC.1, SPK.1, false),
            hex(
                "50 02 44 00 0b 05 06 00 0b 04 bb bb 00 00 00 00 3d 13 01 00 00 00 00 00 00 00 00 00 00 00 00 00 \
                 20 00 00 00 6e 31 01 00 54 32 01 00 14 00 00 00 10 90 00 00 02 00 10 00 80 bb 00 00 01 02 00 00 \
                 00 00 00 00"
            )
        );
        assert_eq!(
            cvp_param(0xbbbb, true, false, MIC.1, SPK.1, false),
            hex(
                "50 02 40 00 0b 05 06 00 0b 04 bb bb 00 00 00 00 3d 13 01 00 00 00 00 00 00 00 00 00 00 00 00 00 \
                 1c 00 00 00 6e 31 01 00 8e 32 01 00 10 00 00 00 01 00 00 00 10 00 00 00 03 00 00 00 00 00 00 00"
            )
        );
    }

    /// The ADSP's ack of `p`: APR_BASIC_RSP_RESULT {opcode, status} from `src_port`.
    fn ack(p: &[u8], src_port: u16, status: u32) -> Vec<u8> {
        let mut r = Vec::new();
        r.extend_from_slice(&[0x50, 0x01, 28, 0, p[4], 4]);
        r.extend_from_slice(&src_port.to_le_bytes());
        r.extend_from_slice(&[p[4], 5, 6, 0]);
        r.extend_from_slice(&p[12..16]);
        r.extend_from_slice(&BASIC_RSP_RESULT.to_le_bytes());
        r.extend_from_slice(&p[16..20]);
        r.extend_from_slice(&status.to_le_bytes());
        r
    }

    /// Poll `a` for 100 ms of fake time from `t0`, answering every command (MVM handle 0x11, CVP 0x22, the core
    /// ready): the opcodes sent and the codec steps asked for.
    fn drive(a: &mut Audio, t0: u64) -> (Vec<u32>, Vec<bool>) {
        let mut log =
            |l: core::fmt::Arguments| assert!(!alloc::format!("{l}").contains("no answer"));
        let (mut ops, mut codecs) = (Vec::new(), Vec::new());
        for now in t0..t0 + 100 {
            match a.poll(now, &mut log) {
                Out::Send(p) => {
                    let op = u32::from_le_bytes([p[16], p[17], p[18], p[19]]);
                    ops.push(op);
                    if op == CORE_GET_STATE {
                        let mut r =
                            packet(SVC_CORE, 0, 0, 0, CORE_GET_STATE_RSP, &1u32.to_le_bytes());
                        r[0] = 0x50;
                        r[1] = 0x01;
                        a.handle(&r, &mut log);
                    } else {
                        let handle = match op {
                            MVM_CREATE_PASSIVE => 0x11,
                            CVP_CREATE_V3 => 0x22,
                            _ => u16::from_le_bytes([p[10], p[11]]),
                        };
                        a.handle(&ack(&p, handle, 0), &mut log);
                    }
                }
                Out::Codecs(on) => {
                    codecs.push(on);
                    a.codecs_done(true, &mut log);
                }
                Out::Publish => panic!("voice/test must never publish PCM"),
                Out::Complete(_, _) => panic!("voice/test must never complete PCM"),
                Out::Nothing => {}
            }
        }
        (ops, codecs)
    }

    #[test]
    fn a_call_starts_and_stops_in_order() {
        let mut a = Audio::default();
        a.set(Mode::Call);
        let (ops, codecs) = drive(&mut a, 0);
        assert!(a.idle() && a.is() == Mode::Call);
        assert_eq!((a.mvm, a.cvp), (0x11, 0x22));
        assert_eq!(codecs, [true]);
        assert_eq!(ops.first(), Some(&CORE_GET_STATE));
        // Linux's order: the mic's port before the voice sessions, the speaker's after START_VOICE
        let voice = ops.iter().position(|&o| o == MVM_START).unwrap();
        let starts: Vec<_> = (0..ops.len())
            .filter(|&i| ops[i] == AFE_DEVICE_START)
            .collect();
        assert_eq!(starts.len(), 2);
        assert!(starts[0] < ops.iter().position(|&o| o == MVM_CREATE_PASSIVE).unwrap());
        assert_eq!(starts[1], ops.len() - 1);
        assert!(voice < starts[1]);
        assert_eq!(ops.len(), 20);
        a.set(Mode::Off);
        let (ops, codecs) = drive(&mut a, 100);
        assert_eq!(
            ops,
            [
                AFE_DEVICE_STOP,
                MVM_STOP,
                MVM_DETACH,
                CVP_DISABLE,
                AFE_DEVICE_STOP,
                DESTROY_SESSION,
                DESTROY_SESSION
            ]
        );
        assert_eq!(codecs, [false]);
        assert_eq!((a.mvm, a.cvp), (0, 0));
        assert!(a.idle() && a.is() == Mode::Off);
    }

    // Dev tools' audio test: both ports and the codecs, then the AFE loopback mic -> amps; stopped in reverse
    #[test]
    fn the_loopback_test_starts_and_stops() {
        assert_eq!(
            afe_loopback(true, MIC, SPK),
            hex(
                "50 02 3c 00 04 05 00 00 04 04 00 00 19 00 00 00 ef 00 01 00 01 90 18 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 05 02 01 00 0b 02 01 00 0c 00 00 00 01 00 00 00 10 90 01 00 01 00 00 00"
            )
        );
        let mut a = Audio::default();
        a.set(Mode::Test);
        let (ops, codecs) = drive(&mut a, 0);
        assert!(a.idle() && a.is() == Mode::Test);
        assert_eq!(codecs, [true]);
        assert_eq!(ops.len(), 10); // core, 2 clocks, 2 x (config, slots, start), loopback
        assert_eq!(ops.iter().filter(|&&o| o == AFE_DEVICE_START).count(), 2);
        assert_eq!(ops.last(), Some(&AFE_SET_PARAM_V2));
        assert!(!ops.contains(&MVM_CREATE_PASSIVE));
        a.set(Mode::Off);
        let (ops, codecs) = drive(&mut a, 100);
        assert_eq!(ops, [AFE_SET_PARAM_V2, AFE_DEVICE_STOP, AFE_DEVICE_STOP]);
        // the loopback's destination (the speaker port) stops before its source
        use Cmd::*;
        assert_eq!(
            a.queue,
            [
                Loopback(false),
                Codecs(false),
                Port(SPK, false),
                Port(MIC, false)
            ]
        );
        assert_eq!(codecs, [false]);
        assert!(a.idle() && a.is() == Mode::Off);
    }

    // Stop then start at once (Dev tools' Stop, Speaker): nothing to do; and a start wanted mid-stop waits for the
    // whole stop, so no port is started twice
    #[test]
    fn a_new_mode_waits_for_the_running_sequence() {
        let mut a = Audio::default();
        a.set(Mode::Test);
        drive(&mut a, 0);
        a.set(Mode::Off);
        a.set(Mode::Test);
        let (ops, _) = drive(&mut a, 100);
        assert_eq!(a.is(), Mode::Test);
        assert!(ops.is_empty()); // wanted again before anything ran: the test just keeps running
        let mut log = |_: core::fmt::Arguments| {};
        a.set(Mode::Off);
        let Out::Send(p) = a.poll(200, &mut log) else {
            panic!("the stop begins")
        };
        a.set(Mode::Test); // mid-stop: no effect until the stop is done
        assert_eq!(a.is(), Mode::Off);
        a.handle(&ack(&p, 0, 0), &mut log);
        let (ops, _) = drive(&mut a, 300);
        assert_eq!(
            &ops[..3],
            &[AFE_DEVICE_STOP, AFE_DEVICE_STOP, CORE_GET_STATE]
        );
        assert_eq!(a.is(), Mode::Test);
    }

    // A call wanted during the test: the test stops first, then the call starts
    #[test]
    fn a_call_during_the_test_stops_the_test_first() {
        let mut a = Audio::default();
        a.set(Mode::Test);
        drive(&mut a, 0);
        a.set(Mode::Call);
        let (ops, codecs) = drive(&mut a, 100);
        assert_eq!(
            &ops[..4],
            &[
                AFE_SET_PARAM_V2,
                AFE_DEVICE_STOP,
                AFE_DEVICE_STOP,
                CORE_GET_STATE
            ]
        );
        assert_eq!(ops.last(), Some(&AFE_DEVICE_START));
        assert!(ops.contains(&MVM_START));
        assert_eq!(codecs, [false, true]);
        assert_eq!(a.is(), Mode::Call);
    }

    #[test]
    fn a_failed_session_create_ends_the_sequence() {
        let mut a = Audio::default();
        let mut log = |_: core::fmt::Arguments| {};
        a.begin(Mode::Call);
        a.want = Mode::Call;
        a.at = a.queue.iter().position(|c| *c == Cmd::MvmCreate).unwrap();
        let Out::Send(p) = a.poll(0, &mut log) else {
            panic!()
        };
        a.handle(&ack(&p, 0, 2), &mut log);
        assert!(a.idle());
        assert_eq!(a.failures, 1);
        assert_eq!(a.poll(1, &mut log), Out::Nothing); // no retry loop
    }

    #[test]
    fn an_unanswered_command_requires_recovery() {
        let mut a = Audio::default();
        let mut n = 0;
        let mut log = |_: core::fmt::Arguments| n += 1;
        a.begin(Mode::Call);
        a.want = Mode::Call;
        a.at = 1; // past the core check
        assert!(matches!(a.poll(0, &mut log), Out::Send(_)));
        assert_eq!(a.poll(2000, &mut log), Out::Nothing);
        assert_eq!(a.poll(3000, &mut log), Out::Nothing);
        assert_eq!((a.at, a.failures, a.failed_hard()), (1, 1, true));
    }
    fn ring_response(a: &mut Audio, p: &[u8]) {
        let op = u32::from_le_bytes(p[16..20].try_into().unwrap());
        let token = u32::from_le_bytes(p[12..16].try_into().unwrap());
        let mut log = |_: core::fmt::Arguments| {};
        let mut r = match op {
            CORE_GET_STATE => packet(
                SVC_CORE,
                0,
                0,
                token,
                CORE_GET_STATE_RSP,
                &1u32.to_le_bytes(),
            ),
            ASM_MAP => packet(SVC_ASM, 0, 0, token, ASM_MAP_RSP, &88u32.to_le_bytes()),
            ADM_OPEN => packet(
                SVC_ADM,
                0,
                0,
                token,
                ADM_OPEN_RSP,
                &[0, 0, 0, 0, 9, 0, 0, 0],
            ),
            ASM_WRITE => {
                let mut payload = Vec::new();
                for w in [a.pcm_phys, ASM_SID, a.map_handle, 0] {
                    payload.extend_from_slice(&w.to_le_bytes());
                }
                packet(SVC_ASM, RING_PORT, RING_PORT, token, ASM_WRITTEN, &payload)
            }
            _ => ack(
                p,
                if op == MVM_CREATE_PASSIVE {
                    0x11
                } else if op == CVP_CREATE_V3 {
                    0x22
                } else {
                    0
                },
                0,
            ),
        };
        r[4] = p[8];
        r[5] = DOMAIN_ADSP;
        a.handle(&r, &mut log);
    }

    #[test]
    fn ringtone_stops_and_unmaps_before_call_audio() {
        let mut a = Audio {
            pcm_phys: 0x90000000,
            pcm_generation: 4,
            ..Default::default()
        };
        a.set(Mode::Ring);
        let mut ops = Vec::new();
        let mut ticket = 0;
        let mut completed = false;
        let mut log = |_: core::fmt::Arguments| {};
        for now in 0..200 {
            match a.poll(now, &mut log) {
                Out::Send(p) => {
                    let op = u32::from_le_bytes(p[16..20].try_into().unwrap());
                    ops.push(op);
                    ring_response(&mut a, &p);
                    if op == ASM_WRITE {
                        a.set(Mode::Call);
                    }
                }
                Out::Publish => {
                    ticket += 1;
                    a.publish_done(Ok(ticket));
                }
                Out::Complete(t, g) => {
                    assert_eq!((t, g), (ticket, 4));
                    completed = true;
                }
                Out::Codecs(_) => a.codecs_done(true, &mut log),
                Out::Nothing => {}
            }
        }
        assert!(completed);
        assert!(a.idle() && a.is() == Mode::Call && !a.failed_hard());
        let close = ops.iter().position(|o| *o == ASM_CLOSE).unwrap();
        let unmap = ops.iter().position(|o| *o == ASM_UNMAP).unwrap();
        let voice = ops.iter().position(|o| *o == MVM_START).unwrap();
        assert!(close < unmap && unmap < voice);
    }

    #[test]
    fn stale_pcm_completion_cannot_release_new_publication() {
        let mut a = Audio {
            pcm_phys: 0x90000000,
            pcm_generation: 4,
            ..Default::default()
        };
        a.queue = alloc::vec![Cmd::Publish, Cmd::AsmWrite];
        a.is = Mode::Ring;
        a.want = Mode::Ring;
        let mut log = |_: core::fmt::Arguments| {};
        assert_eq!(a.poll(0, &mut log), Out::Publish);
        a.publish_done(Ok(42));
        let Out::Send(p) = a.poll(1, &mut log) else {
            panic!()
        };
        let mut bad = packet(SVC_ASM, RING_PORT, RING_PORT, 41, ASM_WRITTEN, &[0; 16]);
        bad[4] = SVC_ASM;
        a.handle(&bad, &mut log);
        assert!(a.waiting.is_some());
        assert!(!a.release);
        ring_response(&mut a, &p);
        assert_eq!(a.poll(2, &mut log), Out::Complete(42, 4));
    }

    #[test]
    fn unsent_command_is_retried_and_failed_codecs_require_recovery() {
        let mut a = Audio::default();
        a.set(Mode::Call);
        let mut log = |_: core::fmt::Arguments| {};
        let first = a.poll(0, &mut log);
        a.send_refused();
        assert_eq!(a.poll(1, &mut log), first);
        a.queue = alloc::vec![Cmd::Codecs(true)];
        a.at = 0;
        a.waiting = Some((0, 2));
        a.codecs_done(false, &mut log);
        assert!(a.failed_hard());
        assert_eq!(a.poll(3, &mut log), Out::Nothing);
    }

    #[test]
    fn off_during_teardown_does_not_permit_modem_only_recovery() {
        let mut a = Audio::default();
        assert!(a.quiescent());
        a.set(Mode::Call);
        drive(&mut a, 0);
        a.set(Mode::Off);
        assert_eq!(a.poll(101, &mut |_| {}), Out::Codecs(false));
        assert_eq!(a.is(), Mode::Off);
        assert!(!a.quiescent());
        a.codecs_done(true, &mut |_| {});
        drive(&mut a, 102);
        assert!(a.quiescent());
    }
    #[test]
    fn failed_live_codec_control_invalidates_running_audio_until_recovery() {
        let mut a = Audio::default();
        a.set(Mode::Call);
        drive(&mut a, 0);
        assert!(a.running());
        a.codec_fault();
        assert!(!a.running());
        assert!(!a.quiescent());
        assert!(a.failed_hard());
        assert_eq!(a.poll(200, &mut |_| {}), Out::Nothing);
        // A fresh owner is created only after the kernel confirms DSP stop.
        assert!(Audio::default().quiescent());
    }

    /// The WRITE_DONE the ADSP sends for a media WRITE packet.
    fn media_done(a: &mut Audio, w: &[u8]) {
        let token = u32::from_le_bytes(w[12..16].try_into().unwrap());
        let mut payload = Vec::new();
        payload.extend_from_slice(&w[20..28]); // its address, both words
        payload.extend_from_slice(&[0; 8]);
        let mut r = packet(SVC_ASM, RING_PORT, RING_PORT, token, ASM_WRITTEN, &payload);
        r[4] = SVC_ASM;
        r[5] = DOMAIN_ADSP;
        a.handle(&r, &mut |_| {});
    }

    /// Start media and return the ops sent.
    fn start_media(a: &mut Audio) -> Vec<u32> {
        a.set(Mode::Media);
        let mut ops = Vec::new();
        for now in 0..100 {
            match a.poll(now, &mut |_| {}) {
                Out::Send(p) => {
                    ops.push(u32::from_le_bytes(p[16..20].try_into().unwrap()));
                    ring_response(a, &p);
                }
                Out::Codecs(_) => a.codecs_done(true, &mut |_| {}),
                Out::Nothing => {}
                o => panic!("{o:?}"),
            }
        }
        ops
    }

    #[test]
    fn media_streams_periods_and_releases_each_once() {
        let mut a = Audio {
            pcm_phys: 0x9000_0000,
            pcm_generation: 4,
            ..Default::default()
        };
        assert_eq!(a.media_slot(), None);
        let ops = start_media(&mut a);
        assert_eq!(*ops.last().unwrap(), ASM_RUN);
        assert!(!ops.contains(&ASM_WRITE));
        assert!(a.running());
        // fill every slot
        let mut writes = Vec::new();
        for t in 1..=MEDIA_SLOTS as u32 {
            let slot = a.media_slot().unwrap();
            writes.push(a.media_write(slot, t, 4));
        }
        assert_eq!(a.media_slot(), None);
        assert_eq!(a.media_in_flight(), MEDIA_SLOTS);
        let w = &writes[2];
        assert_eq!(
            u32::from_le_bytes(w[20..24].try_into().unwrap()),
            0x9000_0000 + MEDIA_OFFSET + 2 * MEDIA_STRIDE as u32
        );
        assert_eq!(
            u32::from_le_bytes(w[32..36].try_into().unwrap()),
            MEDIA_PERIOD as u32
        );
        // a done with a wrong ticket releases nothing
        let mut bad = writes[2].clone();
        bad[12] ^= 0x55;
        media_done(&mut a, &bad);
        assert_eq!(a.poll(200, &mut |_| {}), Out::Nothing);
        media_done(&mut a, &writes[2]);
        assert_eq!(a.poll(201, &mut |_| {}), Out::Complete(3, 4));
        assert_eq!(a.poll(202, &mut |_| {}), Out::Nothing);
        media_done(&mut a, &writes[2]); // a duplicate
        assert_eq!(a.poll(203, &mut |_| {}), Out::Nothing);
        assert_eq!(a.media_slot(), Some(2));
    }

    #[test]
    fn leaving_media_waits_for_the_periods_in_flight() {
        let mut a = Audio {
            pcm_phys: 0x9000_0000,
            pcm_generation: 1,
            ..Default::default()
        };
        start_media(&mut a);
        let w = a.media_write(0, 7, 1);
        a.set(Mode::Ring);
        assert_eq!(a.media_slot(), None, "no new periods while leaving");
        for now in 300..310 {
            assert_eq!(a.poll(now, &mut |_| {}), Out::Nothing);
        }
        assert_eq!(a.is(), Mode::Media);
        media_done(&mut a, &w);
        assert_eq!(a.poll(311, &mut |_| {}), Out::Complete(7, 1));
        let Out::Send(p) = a.poll(312, &mut |_| {}) else {
            panic!()
        };
        assert_eq!(u32::from_le_bytes(p[16..20].try_into().unwrap()), ASM_PAUSE);
        assert_eq!(a.is(), Mode::Off);
    }

    #[test]
    fn a_lost_media_period_does_not_block_a_call_forever() {
        let mut a = Audio {
            pcm_phys: 0x9000_0000,
            pcm_generation: 1,
            ..Default::default()
        };
        start_media(&mut a);
        a.media_write(0, 9, 1);
        a.set(Mode::Call);
        assert_eq!(a.poll(400, &mut |_| {}), Out::Nothing);
        let Out::Send(p) = a.poll(400 + MEDIA_DRAIN_MS, &mut |_| {}) else {
            panic!()
        };
        assert_eq!(u32::from_le_bytes(p[16..20].try_into().unwrap()), ASM_PAUSE);
        // never released: the kernel keeps that range the ADSP's
        assert_eq!(a.media_in_flight(), 1);
    }

    #[test]
    fn unsent_media_write_is_released() {
        let mut a = Audio {
            pcm_phys: 0x9000_0000,
            pcm_generation: 2,
            ..Default::default()
        };
        start_media(&mut a);
        a.media_write(5, 11, 2);
        a.media_unsent(5);
        assert_eq!(a.poll(500, &mut |_| {}), Out::Complete(11, 2));
        assert_eq!(a.media_in_flight(), 0);
    }

    #[test]
    fn media_slots_fit_after_the_ringtone() {
        assert!(MEDIA_OFFSET as usize >= RING_BYTES);
        assert!(MEDIA_OFFSET as usize + MEDIA_SLOTS * MEDIA_STRIDE <= RING_REGION as usize);
    }

    /// Start a mode with the scripted ADSP and return the ops sent.
    fn start(a: &mut Audio, m: Mode) -> Vec<u32> {
        a.set(m);
        let mut ops = Vec::new();
        for now in 0..200 {
            match a.poll(now, &mut |_| {}) {
                Out::Send(p) => {
                    ops.push(u32::from_le_bytes(p[16..20].try_into().unwrap()));
                    ring_response(a, &p);
                }
                Out::Codecs(_) => a.codecs_done(true, &mut |_| {}),
                Out::Nothing => {}
                o => panic!("{o:?}"),
            }
        }
        ops
    }

    fn read_done_for(a: &mut Audio, read: &[u8], status: u32, size: u32) {
        let token = u32::from_le_bytes(read[12..16].try_into().unwrap());
        let mut payload = Vec::new();
        payload.extend_from_slice(&status.to_le_bytes());
        payload.extend_from_slice(&read[20..28]); // the address, both words
        payload.extend_from_slice(&read[28..32]); // the map handle
        payload.extend_from_slice(&size.to_le_bytes());
        payload.extend_from_slice(&[0; 24]);
        let mut r = packet(SVC_ASM, REC_PORT, REC_PORT, token, ASM_READ_DONE, &payload);
        r[4] = SVC_ASM;
        r[5] = DOMAIN_ADSP;
        a.handle(&r, &mut |_| {});
    }

    #[test]
    fn duplex_opens_the_mic_path_and_reads_buffers() {
        let mut a = Audio {
            pcm_phys: 0x9000_0000,
            pcm_generation: 3,
            ..Default::default()
        };
        let ops = start(&mut a, Mode::Duplex);
        let at = |o: u32| ops.iter().position(|x| *x == o).unwrap();
        assert!(at(ASM_OPEN) < at(ASM_OPEN_READ));
        assert!(at(ASM_OPEN_READ) < at(ASM_ENCDEC));
        assert_eq!(ops.iter().filter(|o| **o == ADM_OPEN).count(), 2);
        assert_eq!(*ops.last().unwrap(), ASM_RUN);
        assert!(a.running());
        assert!(a.media_slot().is_some());
        let slot = a.rec_slot().unwrap();
        let read = a.rec_read(slot, 21, 3);
        assert_eq!(
            u32::from_le_bytes(read[20..24].try_into().unwrap()),
            0x9000_0000 + REC_OFFSET
        );
        // another buffer's done, then this one's
        let mut other = read.clone();
        other[20] ^= 0x40;
        read_done_for(&mut a, &other, 0, 1920);
        assert!(a.take_recorded().is_empty());
        read_done_for(&mut a, &read, 0, 1920);
        assert_eq!(a.take_recorded(), alloc::vec![(slot, 21, 3, 1920)]);
        assert_eq!(a.rec_in_flight(), 0);
        // a failed read releases its buffer with no bytes
        let read = a.rec_read(1, 22, 3);
        read_done_for(&mut a, &read, 1, 1920);
        assert_eq!(a.take_recorded(), alloc::vec![(1, 22, 3, 0)]);
    }

    #[test]
    fn media_has_no_read_buffers_and_leaving_duplex_drains_reads() {
        let mut a = Audio {
            pcm_phys: 0x9000_0000,
            pcm_generation: 3,
            ..Default::default()
        };
        let ops = start(&mut a, Mode::Media);
        assert!(!ops.contains(&ASM_OPEN_READ));
        assert_eq!(a.rec_slot(), None);
        let mut b = Audio {
            pcm_phys: 0x9000_0000,
            pcm_generation: 3,
            ..Default::default()
        };
        start(&mut b, Mode::Duplex);
        let read = b.rec_read(0, 30, 3);
        b.set(Mode::Media);
        assert_eq!(b.rec_slot(), None, "no new reads while leaving");
        assert_eq!(b.poll(500, &mut |_| {}), Out::Nothing);
        read_done_for(&mut b, &read, 0, 1920);
        assert_eq!(b.take_recorded().len(), 1);
        let Out::Send(p) = b.poll(501, &mut |_| {}) else {
            panic!()
        };
        assert_eq!(u32::from_le_bytes(p[16..20].try_into().unwrap()), ASM_PAUSE);
    }

    #[test]
    fn read_buffers_fit_after_the_media_periods() {
        assert!(REC_OFFSET as usize >= MEDIA_OFFSET as usize + MEDIA_SLOTS * MEDIA_STRIDE);
        assert!(REC_OFFSET as usize + MEDIA_SLOTS * MEDIA_PERIOD <= RING_REGION as usize);
    }

    #[test]
    fn a_refused_read_or_write_gives_its_buffer_back() {
        let mut a = Audio {
            pcm_phys: 0x9000_0000,
            pcm_generation: 5,
            ..Default::default()
        };
        start(&mut a, Mode::Duplex);
        let read = a.rec_read(3, 40, 5);
        assert_eq!(
            u32::from_le_bytes(read[16..20].try_into().unwrap()),
            0x10dac
        );
        let mut refused = ack(&read, 0, 3); // status 3: unsupported
        refused[4] = SVC_ASM;
        a.handle(&refused, &mut |_| {});
        assert_eq!(a.take_recorded(), alloc::vec![(3, 40, 5, 0)]);
        assert_eq!(a.rec_in_flight(), 0);
        let write = a.media_write(1, 41, 5);
        let mut refused = ack(&write, 0, 1);
        refused[4] = SVC_ASM;
        a.handle(&refused, &mut |_| {});
        assert_eq!(a.media_in_flight(), 0);
        assert_eq!(a.poll(900, &mut |_| {}), Out::Complete(41, 5));
    }

    /// Drive `a` with the scripted ADSP from `t0` for 200 ms of fake time; the packets sent.
    fn run_packets(a: &mut Audio, t0: u64) -> Vec<Vec<u8>> {
        let mut sent = Vec::new();
        for now in t0..t0 + 200 {
            match a.poll(now, &mut |_| {}) {
                Out::Send(p) => {
                    ring_response(a, &p);
                    sent.push(p);
                }
                Out::Codecs(_) => a.codecs_done(true, &mut |_| {}),
                _ => {}
            }
        }
        sent
    }

    fn opcode(p: &[u8]) -> u32 {
        u32::from_le_bytes(p[16..20].try_into().unwrap())
    }

    #[test]
    fn media_on_headphones_uses_the_jack_port_and_its_clocks() {
        let mut a = Audio {
            pcm_phys: 0x9000_0000,
            jack: true,
            ..Default::default()
        };
        a.set(Mode::Media);
        let sent = run_packets(&mut a, 0);
        assert!(a.running() && a.jack_is());
        // MCLK 9.6 MHz, then the bit clock, the I2S config, the port's start
        let clocks: Vec<&Vec<u8>> = sent
            .iter()
            .filter(|p| opcode(p) == AFE_SVC_SET_PARAM)
            .collect();
        assert_eq!(clocks[0], &afe_clock_hz(MCLK, MCLK_HZ, true));
        assert_eq!(clocks[1], &afe_clock_hz(HPH, I2S_BCLK_HZ, true));
        assert!(sent.contains(&afe_i2s_config(HPH)));
        assert!(sent.contains(&afe_start(HPH, true)));
        assert!(!sent.contains(&afe_start(SPK, true)));
        let adm = sent.iter().find(|p| opcode(p) == ADM_OPEN).unwrap();
        assert_eq!(u16::from_le_bytes(adm[24..26].try_into().unwrap()), HPH.1);
        assert_eq!(
            u16::from_le_bytes(adm[32..34].try_into().unwrap()),
            2,
            "stereo COPP"
        );
        // ... fed a stereo stream (FL FR), 20 ms periods of 3840 bytes
        let fmt = sent.iter().find(|p| opcode(p) == ASM_FMT).unwrap();
        assert_eq!(u16::from_le_bytes(fmt[24..26].try_into().unwrap()), 2);
        assert_eq!(fmt[36..38], [1, 2]);
        assert_eq!(a.media_period(), 2 * MEDIA_PERIOD);
        // the I2S config's payload: 36 bytes after the param header
        assert_eq!(afe_i2s_config(HPH).len(), HDR + 4 + 24 + 36);
        // unplugged: media stops on the jack (port, bit clock, MCLK off) and starts again on the amps
        a.jack = false;
        assert_eq!(a.media_slot(), None);
        let sent = run_packets(&mut a, 300);
        let stop = sent
            .iter()
            .position(|p| *p == afe_start(HPH, false))
            .unwrap();
        let bclk_off = sent
            .iter()
            .position(|p| *p == afe_clock_hz(HPH, I2S_BCLK_HZ, false))
            .unwrap();
        let mclk_off = sent
            .iter()
            .position(|p| *p == afe_clock_hz(MCLK, MCLK_HZ, false))
            .unwrap();
        let spk = sent
            .iter()
            .position(|p| *p == afe_start(SPK, true))
            .unwrap();
        assert!(stop < bclk_off && bclk_off < mclk_off && mclk_off < spk);
        assert!(a.running() && !a.jack_is());
    }

    #[test]
    fn recording_with_a_headset_uses_its_mic_and_the_mclk_goes_last() {
        let mut a = Audio {
            pcm_phys: 0x9000_0000,
            jack: true,
            headset: true,
            ..Default::default()
        };
        a.set(Mode::Duplex);
        let sent = run_packets(&mut a, 0);
        assert!(a.running() && a.headset_is() && a.jack_is());
        assert!(sent.contains(&afe_clock_hz(HSMIC, I2S_BCLK_HZ, true)));
        assert!(sent.contains(&afe_i2s_config(HSMIC)));
        assert!(sent.contains(&afe_start(HSMIC, true)));
        assert!(
            !sent.contains(&afe_start(MIC, true)),
            "the built-in mic's port stays off"
        );
        assert_eq!(
            sent.iter()
                .filter(|p| **p == afe_clock_hz(MCLK, MCLK_HZ, true))
                .count(),
            1,
            "one MCLK for both jack ports"
        );
        let tx = sent
            .iter()
            .filter(|p| opcode(p) == ADM_OPEN)
            .find(|p| u16::from_le_bytes(p[22..24].try_into().unwrap()) == 2)
            .unwrap();
        assert_eq!(u16::from_le_bytes(tx[24..26].try_into().unwrap()), HSMIC.1);
        // the headset unplugged: everything stops, the MCLK last, and recording starts again on the DMIC
        a.jack = false;
        a.headset = false;
        let sent = run_packets(&mut a, 300);
        let at = |p: &Vec<u8>| sent.iter().position(|x| x == p).unwrap();
        assert!(at(&afe_start(HPH, false)) < at(&afe_start(HSMIC, false)));
        assert!(
            at(&afe_clock_hz(HSMIC, I2S_BCLK_HZ, false)) < at(&afe_clock_hz(MCLK, MCLK_HZ, false))
        );
        assert!(at(&afe_clock_hz(MCLK, MCLK_HZ, false)) < at(&afe_start(MIC, true)));
        assert!(a.running() && !a.headset_is());
    }

    #[test]
    fn the_slimbus_board_uses_slimbus_ports_without_tdm_clocks() {
        let mut a = Audio {
            slim: true,
            ..Default::default()
        };
        a.set(Mode::Call);
        let sent = run_packets(&mut a, 0);
        let ops: Vec<u32> = sent.iter().map(|p| opcode(p)).collect();
        // no TDM clock, config or slot map: the SLIMbus config, then the port's start, mic first, earpiece last
        assert!(!sent.contains(&afe_clock(SLIM_TX, true)));
        assert!(!sent.contains(&afe_clock(SPK, true)));
        let tx = sent
            .iter()
            .position(|p| *p == afe_slim_config(SLIM_TX, SLIM_TX_CH))
            .unwrap();
        let tx_on = sent
            .iter()
            .position(|p| *p == afe_start(SLIM_TX, true))
            .unwrap();
        let rx = sent
            .iter()
            .position(|p| *p == afe_slim_config(SLIM_RX, SLIM_RX_CH))
            .unwrap();
        let rx_on = sent
            .iter()
            .position(|p| *p == afe_start(SLIM_RX, true))
            .unwrap();
        assert!(tx < tx_on && tx_on < rx && rx < rx_on);
        assert!(sent.contains(&cvp_create(0x4001, 0x4000)));
        assert!(ops.contains(&AFE_SET_PARAM_V2));
        // the config's payload: port, size 36, module, param, size 24, then the 24 bytes
        let c = afe_slim_config(SLIM_RX, SLIM_RX_CH);
        let d = &c[c.len() - 24..];
        assert_eq!(&d[..12], &[1, 0, 0, 0, 0, 0, 16, 0, 0, 0, 1, 0]);
        assert_eq!(d[12], 144);
        assert_eq!(&d[20..], &48_000u32.to_le_bytes());
    }

    #[test]
    fn the_6t_rings_on_its_loudspeaker_and_a_call_moves_there_on_speaker() {
        let mut a = Audio {
            slim: true,
            pcm_phys: 0x1000,
            ..Default::default()
        };
        a.set(Mode::Ring);
        let sent = run_packets(&mut a, 0);
        let clk = sent
            .iter()
            .position(|p| *p == afe_clock_hz(QUAT, I2S_BCLK_HZ, true))
            .unwrap();
        let cfg = sent
            .iter()
            .position(|p| *p == afe_i2s_config_line(QUAT, 2))
            .unwrap();
        let on = sent
            .iter()
            .position(|p| *p == afe_start(QUAT, true))
            .unwrap();
        assert!(clk < cfg && cfg < on);
        assert_eq!(a.slim_route(), Some(1));
        // a call starts on the earpiece; the Speaker button restarts it on the loudspeaker
        let mut c = Audio {
            slim: true,
            ..Default::default()
        };
        c.set(Mode::Call);
        let sent = run_packets(&mut c, 0);
        assert!(sent.contains(&afe_start(SLIM_RX, true)));
        assert_eq!(c.slim_route(), Some(0x100));
        c.speaker = true;
        let sent = run_packets(&mut c, 10_000);
        let rx_off = sent
            .iter()
            .position(|p| *p == afe_start(SLIM_RX, false))
            .unwrap();
        let quat_on = sent
            .iter()
            .position(|p| *p == afe_start(QUAT, true))
            .unwrap();
        assert!(rx_off < quat_on);
        assert!(sent.contains(&cvp_create(0x4001, 0x1006)));
        assert_eq!(c.slim_route(), Some(0x101));
        // and back: the loudspeaker's port and then its clock go off
        c.speaker = false;
        let sent = run_packets(&mut c, 20_000);
        let off = sent
            .iter()
            .position(|p| *p == afe_start(QUAT, false))
            .unwrap();
        let clk_off = sent
            .iter()
            .position(|p| *p == afe_clock_hz(QUAT, I2S_BCLK_HZ, false))
            .unwrap();
        assert!(off < clk_off);
    }
}
