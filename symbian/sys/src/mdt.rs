// SPDX-License-Identifier: Apache-2.0
//! A split Qualcomm firmware's `.mdt` (ELF32 headers + the hash segment): what a TrustZone PAS load streams
//! (HWHUB's ADSP, VENUSD's Venus).

use alloc::vec::Vec;

/// (p_type, p_filesz, p_memsz, p_flags) of a program header
pub type Phdr = (u32, u32, u32, u32);

/// The program headers of an ELF32 .mdt (only what the load needs).
pub fn phdrs(mdt: &[u8]) -> Option<Vec<Phdr>> {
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

/// What the kernel copies: PT_LOAD, not the hash segment, with file data (its zero tail the kernel fills).
pub fn loadable(p: &Phdr) -> bool {
    p.0 == 1 && p.3 & (7 << 24) != 2 << 24 && p.1 > 0 && p.2 > 0
}
