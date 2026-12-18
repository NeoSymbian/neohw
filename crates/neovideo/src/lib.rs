// SPDX-License-Identifier: Apache-2.0
//! NeoVideo (docs hardware/venus.md VN6): hardware video decoding, served by VENUSD.EXE on Venus. One session = one
//! stream; Venus decodes one at a time, so a second OPEN gets KErrInUse and that client decodes in software.
//! - [`op::OPEN`] arg 0 = [`codec`], arg 1 = the container's width | height << 16 (0: unknown; it sizes the input
//!   buffers), arg 2 = des8 of the codec's set-up bytes (H.264: the avcC record; VP9: empty). KErrNotSupported or
//!   KErrNotReady (Venus isn't up): decode in software.
//! - [`op::DECODE`] arg 0 = des8 of one packet as the container gives it (H.264: avcC samples, length-prefixed NAL
//!   units; VP9: a frame or superframe), arg 1 / arg 2 = its time in µs, low and high word. Completes once it is
//!   queued to Venus; while every input buffer is queued the request waits: that is the flow control.
//! - [`op::PICTURE`] arg 0 = writable des8 of [`Picture::SIZE`], arg 1 = writable des8 for the Y plane, arg 2 =
//!   writable des8 for the CbCr plane (NV12: Cb and Cr interleaved), arg 3 = 1 to wait for one. Completes 1 with a
//!   picture, 0 with none (arg 3 = 0), [`END`] once the last picture of a [`op::DRAIN`] is out, or KErrOverflow
//!   (with the header written) if a plane doesn't fit. Planes: [`Picture::height`] rows of [`Picture::stride`]
//!   bytes from the visible picture's first pixel (the last row only [`Picture::width`] bytes); CbCr has half the
//!   rows, rounded up.
//! - [`op::DRAIN`]: the end of the stream; the pictures still held come out, then PICTURE completes [`END`].
//! - [`op::FLUSH`]: a seek; everything queued is dropped, the next packet should be a key frame.
//! - [`op::SHARED`] (1.1, VN5): a picture with no copy, for the display (a VIG plane, DP5) or the GPU (GEM_IMPORT,
//!   GX9). arg 0 = writable des8 of [`Shared::SIZE`], arg 3 = [`shared::WAIT`] | [`shared::CPU`]. Completes with a
//!   new handle, in the client's thread, to the picture's chunk (always > [`END`]); 0 with none (no WAIT); [`END`].
//!   The chunk is VENUSD's own picture buffer: a shared kernel chunk, physically contiguous, mapped cached, the same
//!   kind as NeoDisplay's and NeoGpu's buffers (d_display ENeoDisplayBufferImport, d_gpu ENeoGpuGemImport take it).
//!   NV12: Y at offset 0, CbCr at [`Shared::uv_offset`], both [`Picture::stride`] bytes a row; the visible picture
//!   starts at ([`Shared::x`], [`Shared::y`]) (CbCr at (x, y / 2)). Venus wrote it and nothing in VENUSD did, so a
//!   device reads it as it is; a CPU reader asks for [`shared::CPU`] (VENUSD invalidates the CPU's caches first).
//!   The picture is the client's until [`op::RELEASE`]: Venus decodes into the other buffers meanwhile, so hold few
//!   (2-3; a stream has at least 11 for VP9, its DPB size + 1 or more for H.264). The handle (and any import) may
//!   outlive the session: the pages go with the last reference. Never write into it.
//! - [`op::RELEASE`] (1.1): arg 0 = [`Shared::slot`]: Venus may decode into that picture again. KErrArgument for a
//!   slot this session doesn't hold. A FLUSH keeps held pictures held.
//!
//! A session the firmware fails completes its requests with KErrCorrupt (-20); the client may start over in software.
#![no_std]

pub const NAME: &str = "NeoVideo";
/// major, minor, build
pub const VERSION: (i8, i8, i16) = (1, 1, 0);
/// [`op::PICTURE`]'s completion after the last picture
pub const END: i32 = 2;

pub mod op {
    pub const OPEN: i32 = 1;
    pub const DECODE: i32 = 2;
    pub const PICTURE: i32 = 3;
    pub const DRAIN: i32 = 4;
    pub const FLUSH: i32 = 5;
    /// 1.1: a picture by chunk handle, no copy
    pub const SHARED: i32 = 6;
    /// 1.1: a [`SHARED`] picture back to Venus
    pub const RELEASE: i32 = 7;
}

/// [`op::SHARED`]'s arg 3 bits
pub mod shared {
    /// wait for a picture (else complete 0 with none)
    pub const WAIT: i32 = 1;
    /// the client reads the picture with the CPU: VENUSD makes the CPU's caches current first (~1 ms at 1080p)
    pub const CPU: i32 = 2;
}

pub mod codec {
    pub const H264: i32 = 1;
    pub const VP9: i32 = 2;
}

/// A decoded picture's header.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Picture {
    /// the visible picture
    pub width: u32,
    pub height: u32,
    /// bytes per row, both planes
    pub stride: u32,
    pub pts_us: i64,
}

impl Picture {
    pub const SIZE: usize = 20;

    /// The planes' sizes: Y, then CbCr (its rows are the width rounded up to even).
    pub fn planes(&self) -> (usize, usize) {
        let rows =
            |r: u32, w: u32| r.saturating_sub(1) as usize * self.stride as usize + w as usize;
        (
            rows(self.height, self.width),
            rows(self.height.div_ceil(2), self.width.div_ceil(2) * 2),
        )
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[0..4].copy_from_slice(&self.width.to_le_bytes());
        b[4..8].copy_from_slice(&self.height.to_le_bytes());
        b[8..12].copy_from_slice(&self.stride.to_le_bytes());
        b[12..20].copy_from_slice(&self.pts_us.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let b: &[u8; Self::SIZE] = b.get(..Self::SIZE)?.try_into().ok()?;
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let p = Picture {
            width: w(0),
            height: w(4),
            stride: w(8),
            pts_us: i64::from_le_bytes(b[12..20].try_into().ok()?),
        };
        (p.width <= p.stride && p.stride <= 8192 && p.height <= 8192).then_some(p)
    }
}

/// [`op::SHARED`]'s header: the picture, where it is in its chunk, and the slot to RELEASE.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shared {
    pub picture: Picture,
    pub slot: u32,
    /// the visible picture's first pixel in the coded picture (CbCr: x, y / 2)
    pub x: u32,
    pub y: u32,
    /// the CbCr plane's offset in the chunk (Y at 0)
    pub uv_offset: u32,
    /// the chunk's size in bytes (a multiple of 4 KB)
    pub size: u32,
}

impl Shared {
    pub const SIZE: usize = Picture::SIZE + 20;

    /// The visible planes' offsets in the chunk: Y, then CbCr.
    pub fn offsets(&self) -> (usize, usize) {
        let (s, x, y) = (
            self.picture.stride as usize,
            self.x as usize,
            self.y as usize,
        );
        (y * s + x, self.uv_offset as usize + y / 2 * s + (x & !1))
    }

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        b[..Picture::SIZE].copy_from_slice(&self.picture.to_bytes());
        for (i, v) in [self.slot, self.x, self.y, self.uv_offset, self.size]
            .into_iter()
            .enumerate()
        {
            b[Picture::SIZE + i * 4..Picture::SIZE + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }

    /// `None` unless both visible planes lie inside the chunk.
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        let picture = Picture::from_bytes(b)?;
        let b: &[u8; Self::SIZE] = b.get(..Self::SIZE)?.try_into().ok()?;
        let w = |i: usize| {
            let o = Picture::SIZE + i * 4;
            u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
        };
        let s = Shared {
            picture,
            slot: w(0),
            x: w(1),
            y: w(2),
            uv_offset: w(3),
            size: w(4),
        };
        let ((yo, uvo), (ny, nuv)) = (s.offsets(), picture.planes());
        (yo + ny <= s.uv_offset as usize && uvo + nuv <= s.size as usize).then_some(s)
    }
}

/// The time words DECODE carries.
pub fn split_pts(us: i64) -> (i32, i32) {
    (us as i32, (us >> 32) as i32)
}

pub fn join_pts(lo: i32, hi: i32) -> i64 {
    (hi as i64) << 32 | lo as u32 as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_round_trip() {
        let p = Picture {
            width: 1920,
            height: 1080,
            stride: 1920,
            pts_us: -5_000_000_000,
        };
        assert_eq!(Picture::from_bytes(&p.to_bytes()), Some(p));
        assert_eq!(p.planes(), (1920 * 1080, 1920 * 540));
        let q = Picture {
            width: 99,
            height: 3,
            stride: 128,
            pts_us: 0,
        };
        assert_eq!(q.planes(), (2 * 128 + 99, 128 + 100));
        assert_eq!(Picture::from_bytes(&[0; 4]), None);
        let bad = Picture { stride: 10, ..p };
        assert_eq!(Picture::from_bytes(&bad.to_bytes()), None);
    }

    #[test]
    fn shared_round_trip() {
        // 1080p as Venus lays it out: stride 1920, 1088 rows, CbCr after them; the crop at the top left
        let s = Shared {
            picture: Picture {
                width: 1920,
                height: 1080,
                stride: 1920,
                pts_us: 33_333,
            },
            slot: 5,
            x: 0,
            y: 0,
            uv_offset: 1920 * 1088,
            size: 3_137_536,
        };
        assert_eq!(Shared::from_bytes(&s.to_bytes()), Some(s));
        assert_eq!(s.offsets(), (0, 1920 * 1088));
        let c = Shared { x: 3, y: 4, ..s };
        assert_eq!(c.offsets(), (4 * 1920 + 3, 1920 * 1088 + 2 * 1920 + 2));
        // planes past the chunk or Y running into CbCr
        assert_eq!(
            Shared::from_bytes(&Shared { size: 4096, ..s }.to_bytes()),
            None
        );
        assert_eq!(
            Shared::from_bytes(
                &Shared {
                    uv_offset: 4096,
                    ..s
                }
                .to_bytes()
            ),
            None
        );
        assert_eq!(Shared::from_bytes(&s.to_bytes()[..Picture::SIZE]), None);
    }

    #[test]
    fn pts_words() {
        for t in [0, 1, -1, 33_366, i64::MAX, -(1 << 40)] {
            let (lo, hi) = split_pts(t);
            assert_eq!(join_pts(lo, hi), t);
        }
    }
}
