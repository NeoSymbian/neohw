// SPDX-License-Identifier: Apache-2.0
//! KEYSTORE.EXE (docs hardware/keystore.md, browser WB10e): NeoKeyStore. At its first start it makes a random
//! 256-bit key (the kernel's secure RNG) and keeps it in `C:\private\e0003006\key`; it seals and unseals blobs for its
//! clients with it (`keystore-ipc`: AES-256-GCM, bound to the client's SID). A client starts it when it isn't running
//! (`keystore_ipc::KeyStore::connect`); it stays up. A key file it can't read is never replaced: requests fail instead.
#![no_std]
extern crate alloc;

use core::ops::ControlFlow;
use e32::ipc::TVersion;
use e32::server::{self, Message, Server, Service};
use e32::sys::err;
use e32::{dprintln, rt, time};
use keystore_ipc::{KEY_LEN, MAX, NONCE_LEN, op};

const DIR: &str = "C:\\private\\e0003006\\";
const KEY: &str = "C:\\private\\e0003006\\key";

/// The kernel's secure RNG (KErrNotReady until its entropy pool is seeded, early in a boot): tried for up to 30 s.
fn random(buf: &mut [u8]) -> Result<(), i32> {
    let t0 = time::millis();
    loop {
        match e32::sys::math_secure_random(buf) {
            0 => return Ok(()),
            err::KERR_NOT_READY if time::millis() - t0 < 30_000 => time::sleep(100_000),
            e => return Err(e),
        }
    }
}

/// The key: read, or made and saved when there is none. A key is used only once it is saved whole, so a file of
/// another length (a cut during the first save) never sealed anything and is replaced; a read error is not.
fn key() -> Result<[u8; KEY_LEN], i32> {
    let saved = match sys::load_private(KEY, KEY_LEN + 1) {
        Ok(b) => b.try_into().map_err(|b: alloc::vec::Vec<u8>| b.len()),
        Err(err::KERR_NOT_FOUND | err::KERR_PATH_NOT_FOUND) => Err(0),
        Err(e) => return Err(e),
    };
    match saved {
        Ok(k) => Ok(k),
        Err(len) => {
            if len > 0 {
                dprintln!("[keystore] a {}-byte key file replaced", len);
            }
            let mut k = [0; KEY_LEN];
            random(&mut k)?;
            sys::replace_private(DIR, "key", &k)?;
            dprintln!("[keystore] a new key made");
            Ok(k)
        }
    }
}

struct KeyStore {
    key: Result<[u8; KEY_LEN], i32>,
}

impl KeyStore {
    fn request(&self, msg: &Message) -> Result<usize, i32> {
        let key = self.key.as_ref().map_err(|_| err::KERR_NOT_READY)?;
        if msg.des_len(0)? > keystore_ipc::sealed_len(MAX) {
            return Err(err::KERR_ARGUMENT);
        }
        let input = msg.read8_vec(0)?;
        let sid = msg.client_sid();
        let out = match msg.function() {
            op::SEAL if input.len() <= MAX => {
                let mut nonce = [0; NONCE_LEN];
                random(&mut nonce)?;
                keystore_ipc::seal(key, nonce, sid, &input)
            }
            op::SEAL => return Err(err::KERR_ARGUMENT),
            op::UNSEAL => keystore_ipc::unseal(key, sid, &input)?,
            _ => return Err(err::KERR_NOT_SUPPORTED),
        };
        if msg.des_max_len(1)? < out.len() {
            return Err(err::KERR_OVERFLOW);
        }
        msg.write8(1, &out, 0)?;
        Ok(out.len())
    }
}

impl Service for KeyStore {
    type Session = ();

    fn connect(&mut self, version: TVersion) -> Result<(), i32> {
        if version.major == keystore_ipc::VERSION.0 {
            Ok(())
        } else {
            Err(err::KERR_NOT_SUPPORTED)
        }
    }

    fn message(&mut self, _: &mut (), msg: Message) {
        let r = self.request(&msg);
        msg.complete(r.map_or_else(|e| e, |n| n as i32));
    }

    fn disconnect(&mut self, _: ()) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
}

fn main() -> i32 {
    let server = match Server::create(keystore_ipc::NAME) {
        Ok(s) => s,
        Err(e) => {
            dprintln!("[keystore] name taken ({}): exiting", e);
            return 0;
        }
    };
    let key = key();
    match &key {
        Ok(_) => dprintln!("[keystore] start: serving NeoKeyStore"),
        // never replaced: a new key would lose every sealed file for good
        Err(e) => dprintln!("[keystore] no key ({}): every request fails", e),
    }
    e32::process::rendezvous(0);
    let mut ks = KeyStore { key };
    let r = rt::block_on(server::serve(&server, &mut ks));
    dprintln!("[keystore] receive failed ({:?})", r);
    0
}

e32::main!(main);
