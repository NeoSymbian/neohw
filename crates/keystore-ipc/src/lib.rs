// SPDX-License-Identifier: Apache-2.0
//! NeoKeyStore's contract (docs hardware/keystore.md, browser WB10e): KEYSTORE.EXE holds a random 256-bit key in its private
//! folder and seals and unseals blobs for its clients (WIFID's saved networks, NEOWEBE's passwords), so a file copied
//! off C: is no use without the phone. It doesn't protect against code that reads every private folder.
//!
//! - [`NAME`], [`VERSION`], [`op`]: the IPC contract. A client connects only to the process with SID [`UID`].
//! - [`seal`] / [`unseal`]: the blob, `MAGIC, nonce 12, ciphertext, tag 16`, AES-256-GCM with `MAGIC || client SID`
//!   as associated data: a blob unseals only for the client that sealed it.
#![no_std]
extern crate alloc;

use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use alloc::vec::Vec;

#[cfg(feature = "client")]
mod client;
#[cfg(feature = "client")]
pub use client::KeyStore;

/// The server's name (`!`: only a process with ProtServ, i.e. a ROM EXE, may register it).
pub const NAME: &str = "!NeoKeyStore";
/// KEYSTORE.EXE's UID3 = its secure ID (`symbian/exes.txt`).
pub const UID: u32 = 0xE000_3006;
/// The EXE a client starts when the server isn't running.
pub const EXE: &str = "KEYSTORE.EXE";
/// (major, minor, build)
pub const VERSION: (u8, u8, u16) = (1, 0, 0);

/// Requests. Both: arg 0 = the input (8-bit descriptor), arg 1 = the output, at least [`sealed_len`] (SEAL) or the
/// blob's length (UNSEAL); completes with the output's length or an error: `KErrArgument` (input over [`MAX`]),
/// `KErrOverflow` (output too short), `KErrCorrupt` (not a blob, another client's blob, or damaged), `KErrNotReady`
/// (no key).
pub mod op {
    pub const SEAL: i32 = 1;
    pub const UNSEAL: i32 = 2;
}

/// The start of every blob; also tells a sealed file from the plain one it replaced.
pub const MAGIC: [u8; 4] = *b"NKS1";
pub const KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;
pub const TAG_LEN: usize = 16;
/// The bytes a blob adds to its plaintext.
pub const OVERHEAD: usize = MAGIC.len() + NONCE_LEN + TAG_LEN;
/// The largest plaintext.
pub const MAX: usize = 256 * 1024;

pub const KERR_CORRUPT: i32 = -20;

/// The blob's length for `plain` bytes.
pub const fn sealed_len(plain: usize) -> usize {
    plain + OVERHEAD
}

/// `bytes` is a sealed blob (else: a plain file from before the key store).
pub fn is_sealed(bytes: &[u8]) -> bool {
    bytes.len() >= OVERHEAD && bytes.starts_with(&MAGIC)
}

fn aad(sid: u32) -> [u8; 8] {
    let mut a = [0; 8];
    a[..4].copy_from_slice(&MAGIC);
    a[4..].copy_from_slice(&sid.to_le_bytes());
    a
}

/// Seal `plain` for the client with secure ID `sid`; `nonce` must be fresh random bytes for every call.
pub fn seal(key: &[u8; KEY_LEN], nonce: [u8; NONCE_LEN], sid: u32, plain: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(sealed_len(plain.len()));
    b.extend_from_slice(&MAGIC);
    b.extend_from_slice(&nonce);
    b.extend_from_slice(plain);
    let tag = Aes256Gcm::new(key.into())
        .encrypt_inout_detached(
            &Nonce::from(nonce),
            &aad(sid),
            (&mut b[OVERHEAD - TAG_LEN..]).into(),
        )
        .expect("AES-GCM takes up to 64 GB");
    b.extend_from_slice(&tag);
    b
}

/// The plaintext of `blob`, sealed for `sid`; [`KERR_CORRUPT`] if it isn't one, is another client's, or was changed.
pub fn unseal(key: &[u8; KEY_LEN], sid: u32, blob: &[u8]) -> Result<Vec<u8>, i32> {
    if !is_sealed(blob) {
        return Err(KERR_CORRUPT);
    }
    let (head, rest) = blob.split_at(MAGIC.len() + NONCE_LEN);
    let (body, tag) = rest.split_at(rest.len() - TAG_LEN);
    let mut nonce = [0; NONCE_LEN];
    nonce.copy_from_slice(&head[MAGIC.len()..]);
    let mut plain = body.to_vec();
    Aes256Gcm::new(key.into())
        .decrypt_inout_detached(
            &Nonce::from(nonce),
            &aad(sid),
            plain.as_mut_slice().into(),
            &Tag::try_from(tag).map_err(|_| KERR_CORRUPT)?,
        )
        .map_err(|_| KERR_CORRUPT)?;
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];
    const NONCE: [u8; 12] = [9; 12];

    #[test]
    fn round_trip_and_empty() {
        for plain in [&b"github.com\tme\thunter2\n"[..], b""] {
            let b = seal(&KEY, NONCE, 0xE000_7008, plain);
            assert_eq!(b.len(), sealed_len(plain.len()));
            assert!(is_sealed(&b));
            assert!(plain.is_empty() || !b.windows(plain.len()).any(|w| w == plain));
            assert_eq!(unseal(&KEY, 0xE000_7008, &b).unwrap(), plain);
        }
    }

    #[test]
    fn known_answer() {
        // NIST GCM test case 13 (AES-256, zero key and IV, empty plaintext, no AAD) checks the cipher itself
        let tag = Aes256Gcm::new(&[0u8; 32].into())
            .encrypt_inout_detached(&Nonce::from([0u8; 12]), &[], (&mut [][..]).into())
            .unwrap();
        assert_eq!(
            tag.as_slice(),
            [
                0x53, 0x0f, 0x8a, 0xfb, 0xc7, 0x45, 0x36, 0xb9, 0xa9, 0x63, 0xb4, 0xf1, 0xc4, 0xcb,
                0x73, 0x8b
            ]
        );
    }

    #[test]
    fn refuses_other_clients_keys_damage_and_plain_files() {
        let b = seal(&KEY, NONCE, 0xE000_4002, b"secret");
        assert_eq!(unseal(&KEY, 0xE000_7008, &b), Err(KERR_CORRUPT));
        assert_eq!(unseal(&[8; 32], 0xE000_4002, &b), Err(KERR_CORRUPT));
        for i in 0..b.len() {
            let mut d = b.clone();
            d[i] ^= 1;
            assert_eq!(unseal(&KEY, 0xE000_4002, &d), Err(KERR_CORRUPT), "byte {i}");
        }
        assert_eq!(
            unseal(&KEY, 0xE000_4002, &b[..b.len() - 1]),
            Err(KERR_CORRUPT)
        );
        assert_eq!(unseal(&KEY, 0xE000_4002, b"NKS1"), Err(KERR_CORRUPT));
        // a plain wifi.dat starts with an SSID length (1..=32), a plain password store with a host name
        assert!(!is_sealed(b"\x04home0123456789012345678901234567890123"));
        assert!(!is_sealed(b"github.com\tme\thunter2\n"));
    }
}
