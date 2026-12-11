// SPDX-License-Identifier: Apache-2.0
//! The client: a session with KEYSTORE.EXE, started on demand (the server stays up once started).
//!
//! ```ignore
//! let ks = KeyStore::connect()?;
//! let blob = ks.seal(b"secret")?;
//! assert_eq!(ks.unseal(&blob)?, b"secret");
//! ```

use crate::{EXE, NAME, UID, VERSION, op, sealed_len};
use alloc::vec;
use alloc::vec::Vec;
use e32::ipc::{Session, TIpcArgs, TVersion};
use e32::process::Process;
use e32::sys::{TPtr8, TPtrC8, err};
use e32::time;

/// How long a started KEYSTORE.EXE gets to register its name (its key file is read once, at start).
const START_MS: u64 = 5_000;

/// A session with NeoKeyStore. Bound to the thread that connected.
pub struct KeyStore(Session);

impl KeyStore {
    /// Connect to KEYSTORE.EXE (only the real one: SID [`UID`]), starting it if it isn't running.
    pub fn connect() -> Result<Self, i32> {
        let (major, minor, build) = VERSION;
        let v = TVersion {
            major,
            minor,
            build,
        };
        let mut started: Option<u64> = None;
        loop {
            match Session::connect_checked(NAME, v, UID) {
                Ok(s) => return Ok(KeyStore(s)),
                Err(err::KERR_NOT_FOUND) => match started {
                    None => {
                        // a second copy started by another client at the same time sees the name taken and exits
                        Process::spawn(EXE, "")?.resume();
                        started = Some(time::millis());
                    }
                    Some(t) if time::millis() - t < START_MS => time::sleep(20_000),
                    Some(_) => return Err(err::KERR_NOT_FOUND),
                },
                Err(e) => return Err(e),
            }
        }
    }

    /// `plain` sealed for this process (its SID): only it can unseal the blob.
    pub fn seal(&self, plain: &[u8]) -> Result<Vec<u8>, i32> {
        self.call(op::SEAL, plain, sealed_len(plain.len()))
    }

    /// The plaintext of a blob this process sealed; `KErrCorrupt` for anything else.
    pub fn unseal(&self, blob: &[u8]) -> Result<Vec<u8>, i32> {
        self.call(op::UNSEAL, blob, blob.len())
    }

    fn call(&self, function: i32, input: &[u8], out_len: usize) -> Result<Vec<u8>, i32> {
        let i = TPtrC8::new(input);
        let mut out = vec![0u8; out_len];
        let mut o = TPtr8::new(&mut out);
        let mut a = TIpcArgs::new();
        a.desc8(0, &i).des8(1, &mut o);
        self.0.send_receive(function, &a)?;
        let n = o.len();
        out.truncate(n);
        Ok(out)
    }
}
