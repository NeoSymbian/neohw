// SPDX-License-Identifier: Apache-2.0
//! (C10) The kernel's CellLink and NEONET follow the data bearer (`Cellular::link`): up, MODEMD starts the link on
//! the QMAP mux, then tells NEONET the addresses (NeoNet CELL_LINK); down, it stops the link and tells NEONET.
//! NEONET is started when it isn't running: data must work with Wi-Fi (WIFID, its other starter) off.
use e32::dprintln;
use e32::sys::err;
use net::client::Net;
use net::proto::CellLink;
use sys::{CELL_LINK, cell_link};

/// NEONET's spawn and connect are tried again this often while it isn't there.
const RETRY_MS: u64 = 2_000;

#[derive(Default)]
pub struct Link {
    /// what NEONET was told last (and the kernel's link is started for, when up)
    applied: Option<CellLink>,
    started: bool,
    net: Option<Net>,
    next_try: u64,
}

impl Link {
    /// Bring the kernel and NEONET to `want`. `Err`: the kernel refused to start the link (the bearer goes down).
    pub fn sync(&mut self, want: Option<CellLink>, now: u64) -> Result<(), i32> {
        if want == self.applied || (want.is_some() && now < self.next_try) {
            return Ok(());
        }
        let Some(link) = want else {
            if self.started {
                // SAFETY: STOP takes no buffer; a1 is only the op number.
                let r = unsafe {
                    sys::hal(CELL_LINK, cell_link::STOP as *mut u8, core::ptr::null_mut())
                };
                dprintln!("[modemd] cell link stop -> {}", r);
                self.started = false;
            }
            // NEONET drops the cellular interface; one that isn't running has nothing to drop
            if self.applied.take().is_some()
                && let Some(n) = &self.net
                && let Err(e) = n.cell_link(&CellLink::default())
            {
                dprintln!("[modemd] NeoNet cell link down failed ({})", e);
                self.net = None;
            }
            return Ok(());
        };
        if !self.started {
            let mux = modem::wds::MUX_ID as usize;
            // SAFETY: START takes the mux id as a number in a2, no buffer.
            let r = unsafe { sys::hal(CELL_LINK, cell_link::START as *mut u8, mux as *mut u8) };
            dprintln!("[modemd] cell link start (mux {}) -> {}", mux, r);
            if r < 0 {
                return Err(r);
            }
            self.started = true;
        }
        match self.tell(&link) {
            Ok(()) => {
                dprintln!(
                    "[modemd] NeoNet told: cellular up (IPv4 {}, IPv6 {}, MTU {})",
                    link.v4.is_some(),
                    link.v6.is_some(),
                    link.mtu
                );
                self.applied = Some(link);
            }
            Err(e) => {
                dprintln!("[modemd] NeoNet cell link failed ({}): again soon", e);
                self.next_try = now.saturating_add(RETRY_MS);
            }
        }
        Ok(())
    }

    // shortcut: a NEONET that restarts while the link is up hears of it only at the next change; resend once NEONET
    // can say it restarted (NeoNet STATUS's bearer)
    fn tell(&mut self, link: &CellLink) -> Result<(), i32> {
        if self.net.is_none() {
            match Net::connect() {
                Ok(n) => self.net = Some(n),
                Err(err::KERR_NOT_FOUND) => {
                    // a second copy exits at once (its server name is taken)
                    match e32::process::Process::spawn("NEONET.EXE", "") {
                        Ok(p) => {
                            p.resume();
                            dprintln!("[modemd] NEONET started");
                        }
                        Err(e) => dprintln!("[modemd] NEONET spawn failed ({})", e),
                    }
                    return Err(err::KERR_NOT_FOUND);
                }
                Err(e) => return Err(e),
            }
        }
        let r = self.net.as_ref().map_or(Ok(()), |n| n.cell_link(link));
        if r.is_err() {
            self.net = None; // connect again: NEONET may have gone
        }
        r
    }
}
