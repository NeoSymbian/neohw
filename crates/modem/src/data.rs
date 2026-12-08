// SPDX-License-Identifier: Apache-2.0
//! (C10b, D13) The cellular data bearer: two WDS clients (IPv4, IPv6) on one QMAP mux, WDA's data format once per
//! modem generation, the network mode (NAS) and the modem's 3GPP profiles (the APNs).
//!
//! The bearer comes up when data is on, the network has us attached for packet data, we aren't roaming (or roaming
//! is allowed), airplane mode is off and HWHUB finished the IPA handshake with this modem: WDA Set Data Format, then
//! for each family Bind Mux Data Port, Set IP Family, Start Network and Get Current Settings. It is up as soon as
//! one family is; [`Cellular::link`] then gives MODEMD what to tell the kernel (CellLink start) and NEONET
//! (NeoNet CELL_LINK). Any drop tears the whole bearer down and tries again later, backing off.

use crate::{Cellular, KERR_ARGUMENT, KERR_IN_USE, KERR_NOT_READY, dpm, nas, qmi, wda, wds};
use alloc::vec::Vec;
use hub_ipc::Bus;
use modem_ipc::{Apn, DataStatus, data};
use net::proto::CellLink;

/// Our client ports (hub's 0x20-0x2f range): WDS for IPv4, WDS for IPv6, WDA, DPM.
pub const WDS_V4: u32 = 0x2a;
pub const WDS_V6: u32 = 0x2b;
pub const WDA_PORT: u32 = 0x2c;
pub const DPM_PORT: u32 = 0x2d;
/// The first retry after a failure or a drop; each failure doubles it up to [`RETRY_MAX_MS`].
const RETRY_MS: u64 = 5_000;
const RETRY_MAX_MS: u64 = 120_000;
/// A bring-up that hasn't finished in this long is abandoned (and retried).
const BRINGUP_MS: u64 = 60_000;
/// A mode or profile request the modem hasn't answered in this long: KErrTimedOut.
const ANSWER_MS: u64 = 15_000;
const KERR_NOT_FOUND: i32 = -1;
const KERR_ACCESS_DENIED: i32 = -21;
const KERR_TIMED_OUT: i32 = -33;
/// QMI "no effect": a client already bound, or already in that family.
const QMI_NO_EFFECT: u16 = 26;
/// The MTU when the network gives none.
const MTU: u16 = 1500;

/// Where one family's bring-up is; `Bind`..`Settings` wait for that request's answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Step {
    #[default]
    Idle,
    Bind,
    Family,
    Start,
    Settings,
    Up,
    Failed,
}

#[derive(Clone, Copy, Debug, Default)]
struct Family {
    step: Step,
    /// the transaction of the request `step` waits for
    txn: u16,
    /// bound to the mux and its family set, once per modem generation
    prepared: bool,
    handle: Option<u32>,
    settings: wds::Settings,
}

/// A profile request with the modem: Save(the profile changed, 0 = new) or Delete(id).
#[derive(Clone, Copy, Debug)]
enum ApnOp {
    Save(u8),
    Delete(u8),
}

#[derive(Debug, Default)]
pub struct Data {
    /// (op SET_DATA) mobile data on, roaming allowed; in memory only, the shell replays them at every connect
    pub enabled: bool,
    pub roaming: bool,
    /// (op SET_MODE) the `MODE_*` the user wants
    pub mode: u8,
    /// (op APN_SELECT) the profile Start Network uses, 0 = the modem's default
    pub profile: u8,
    /// DPM Open Port, then WDA Set Data Format: (txn, answered) for this modem generation
    dpm: Option<(u16, bool)>,
    format: Option<(u16, bool)>,
    fam: [Family; 2],
    bearer: u8,
    /// the last failure's (verbose type, reason)
    reason: (u8, u16),
    since: u64,
    retry_at: u64,
    backoff: u64,
    /// the mode with the modem: (txn, mode, since); what it took; the outcome for MODEMD's held SET_MODE
    mode_txn: Option<(u16, u8, u64)>,
    mode_applied: Option<u8>,
    mode_done: Option<i32>,
    /// the profiles as last read, the modem's default one; a reading in progress (list, the settings reads still to
    /// do, one at a time: `reads[0]` is in flight, results)
    profiles: Vec<wds::Profile>,
    profiles_read: bool,
    default_profile: Option<u8>,
    list_txn: Option<u16>,
    reads: Vec<(u16, u8)>,
    loading: Vec<wds::Profile>,
    apn_op: Option<(u16, ApnOp, u64)>,
    /// A profile change's outcome, held until the list is read again (and since when): Settings lists right after it
    apn_listing: Option<(i32, u64)>,
    apn_done: Option<i32>,
}

impl Data {
    /// What a modem restart keeps: the user's settings and the profiles read (they live in the modem's NV). A request
    /// it lost completes: the mode is applied again once NAS is back, a profile change is unknown (not ready).
    pub fn restarted(self) -> Self {
        Self {
            enabled: self.enabled,
            roaming: self.roaming,
            mode: self.mode,
            profile: self.profile,
            profiles: self.profiles,
            profiles_read: self.profiles_read,
            default_profile: self.default_profile,
            mode_done: self.mode_done.or(self.mode_txn.map(|_| 0)),
            apn_done: self
                .apn_done
                .or(self.apn_listing.map(|l| l.0))
                .or(self.apn_op.map(|_| KERR_NOT_READY)),
            ..Self::default()
        }
    }
}

fn refs(t: &wds::Tlvs) -> Vec<(u8, &[u8])> {
    t.iter().map(|(k, v)| (*k, v.as_slice())).collect()
}

const fn port(i: usize) -> u32 {
    if i == 0 { WDS_V4 } else { WDS_V6 }
}
const fn family(i: usize) -> u8 {
    if i == 0 { wds::V4 } else { wds::V6 }
}

impl Cellular {
    /// (op SET_DATA) Data on/off and roaming allowed; the bearer follows from the next tick.
    pub fn set_data(&mut self, enabled: bool, roaming: bool) {
        if (enabled, roaming) != (self.data.enabled, self.data.roaming) {
            self.data.retry_at = 0;
            self.data.backoff = 0;
        }
        self.data.enabled = enabled;
        self.data.roaming = roaming;
        self.data_status();
    }

    /// (op SET_MODE) `Ok(true)`: sent, the outcome comes through [`Cellular::take_mode_done`]; `Ok(false)`: nothing to
    /// send now (the modem has it already, or it goes once NAS is up with IPA).
    pub fn set_mode(&mut self, p: &mut dyn Bus, mode: u8) -> Result<bool, i32> {
        if mode > data::MODE_2G {
            return Err(KERR_ARGUMENT);
        }
        if self.data.mode_txn.is_some() {
            return Err(KERR_IN_USE);
        }
        self.data.mode = mode;
        self.data_status();
        if mode == self.data.mode_applied.unwrap_or(data::MODE_AUTO) {
            return Ok(false);
        }
        self.data.mode_done = None; // an earlier, unheld outcome (NAS's own re-apply) isn't this request's
        Ok(self.apply_mode(p))
    }

    /// The mode to the modem, only with IPA running (without it the modem stays voice-only, `serving`).
    fn apply_mode(&mut self, p: &mut dyn Bus) -> bool {
        if !self.state.ipa_up {
            return false;
        }
        let mode = self.data.mode;
        let bits = nas::mode_bits(mode);
        let Some(txn) = self.port_request(
            p,
            crate::NAS_PORT,
            nas::SET_SYSTEM_SELECTION,
            &nas::mode_selection(&bits),
            false,
        ) else {
            return false;
        };
        self.data.mode_txn = Some((txn, mode, self.now));
        true
    }

    /// NAS answered our mode: true if it was ours.
    pub(crate) fn mode_answer(&mut self, p: &mut dyn Bus, m: &qmi::Msg) -> bool {
        let Some((_, mode, _)) = self.data.mode_txn.filter(|t| t.0 == m.txn) else {
            return false;
        };
        self.data.mode_txn = None;
        let r = match m.result() {
            Some(Ok(())) => {
                self.data.mode_applied = Some(mode);
                0
            }
            Some(Err(e)) => -1000 - i32::from(e),
            None => -20,
        };
        p.log(format_args!("nas: mode {mode} -> {r}"));
        self.data.mode_done = Some(r);
        self.data_status();
        true
    }

    /// The outcome of the last SET_MODE sent to the modem, once.
    pub fn take_mode_done(&mut self) -> Option<i32> {
        self.data.mode_done.take()
    }

    /// The outcome of the last APN_SAVE (the profile id) or APN_DELETE (0), once.
    pub fn take_apn_done(&mut self) -> Option<i32> {
        self.data.apn_done.take()
    }

    /// (op APN_LIST) the profiles as [`Apn::write`] records (never a password): (count, bytes written).
    pub fn apn_list(&self, out: &mut [u8]) -> Result<(usize, usize), i32> {
        if !self.data.profiles_read {
            return Err(KERR_NOT_READY);
        }
        let d = &self.data;
        let (mut count, mut at) = (0, 0);
        for pr in d.profiles.iter().take(data::MAX_APNS) {
            let is_default = d.default_profile == Some(pr.id);
            let a = Apn {
                id: pr.id,
                is_default,
                selected: if d.profile == 0 {
                    is_default
                } else {
                    d.profile == pr.id
                },
                has_password: pr.has_password,
                auth: pr.auth,
                ip: pr.ip,
                name: &pr.name,
                apn: &pr.apn,
                user: &pr.user,
                password: None,
            };
            // a profile whose texts are too long to list is skipped; one that doesn't fit ends the list
            if a.name.len().max(a.apn.len()).max(a.user.len()) > data::MAX_TEXT {
                continue;
            }
            let Some(n) = a.write(out.get_mut(at..).unwrap_or_default()) else {
                break;
            };
            at += n;
            count += 1;
        }
        Ok((count, at))
    }

    /// (op APN_SAVE) a new profile (id 0) or a change to one; the outcome through [`Cellular::take_apn_done`].
    pub fn apn_save(&mut self, p: &mut dyn Bus, a: &Apn) -> Result<(), i32> {
        self.apn_ready()?;
        if a.id != 0 && !self.data.profiles.iter().any(|pr| pr.id == a.id) {
            return Err(KERR_NOT_FOUND);
        }
        let mut t = wds::save(a);
        let id = if a.id == 0 {
            wds::CREATE_PROFILE
        } else {
            wds::MODIFY_PROFILE
        };
        let sent = self.port_request(p, WDS_V4, id, &refs(&t), false);
        for (_, v) in &mut t {
            hub_ipc::wipe(v); // it may carry the password
        }
        self.apn_sent(sent, ApnOp::Save(a.id))
    }

    /// (op APN_DELETE) never the modem's default profile.
    pub fn apn_delete(&mut self, p: &mut dyn Bus, id: u8) -> Result<(), i32> {
        self.apn_ready()?;
        if id == 0 || !self.data.profiles.iter().any(|pr| pr.id == id) {
            return Err(KERR_NOT_FOUND);
        }
        if self.data.default_profile == Some(id) {
            return Err(KERR_ACCESS_DENIED);
        }
        let sent = self.port_request(
            p,
            WDS_V4,
            wds::DELETE_PROFILE,
            &refs(&wds::profile_id(id)),
            false,
        );
        self.apn_sent(sent, ApnOp::Delete(id))
    }

    fn apn_ready(&self) -> Result<(), i32> {
        if self.data.apn_op.is_some() || self.data.apn_listing.is_some() {
            return Err(KERR_IN_USE);
        }
        if !self.data.profiles_read {
            return Err(KERR_NOT_READY);
        }
        Ok(())
    }

    fn apn_sent(&mut self, sent: Option<u16>, op: ApnOp) -> Result<(), i32> {
        let txn = sent.ok_or(KERR_NOT_READY)?;
        self.data.apn_op = Some((txn, op, self.now));
        self.data.apn_done = None; // an outcome nobody took (its caller left) isn't this request's
        Ok(())
    }

    /// (op APN_SELECT) the profile the bearer uses, 0 = the modem's default; a bearer that is up (or coming up)
    /// restarts with it. An id is checked against the profiles once they were read (the shell replays it at boot).
    pub fn apn_select(&mut self, p: &mut dyn Bus, id: u8) -> Result<(), i32> {
        let d = &self.data;
        if id != 0 && d.profiles_read && !d.profiles.iter().any(|pr| pr.id == id) {
            return Err(KERR_NOT_FOUND);
        }
        if id != self.data.profile {
            self.data.profile = id;
            self.bearer_restart(p);
        }
        self.data_status();
        Ok(())
    }

    /// What MODEMD tells the kernel and NEONET: the link while the bearer is up (QMAP mux [`wds::MUX_ID`]).
    pub fn link(&self) -> Option<CellLink> {
        if self.data.bearer != data::UP {
            return None;
        }
        let [v4, v6] = self
            .data
            .fam
            .map(|f| (f.step == Step::Up).then_some(f.settings));
        let mtu = [v4, v6]
            .iter()
            .flatten()
            .filter_map(|s| s.mtu)
            .min()
            .unwrap_or(MTU);
        Some(CellLink {
            up: true,
            mtu,
            v4: v4.and_then(|s| s.v4),
            v6: v6.and_then(|s| s.v6),
        })
    }

    /// MODEMD couldn't start the kernel's CellLink: the bearer goes down and is tried again later.
    pub fn data_link_failed(&mut self, p: &mut dyn Bus) {
        p.log(format_args!("wds: the link didn't start; bearer down"));
        self.bearer_failed(p);
    }

    /// May the bearer be up now (the gate)?
    fn data_allowed(&self) -> bool {
        use modem_ipc::reg::{HOME, ROAMING};
        let reg = self.status.reg;
        self.data.enabled
            && !self.status.airplane
            && self.state.ipa_ready
            && !self.state.radio_failed
            && matches!(reg, HOME | ROAMING)
            && self.ps == 1
            && (reg != ROAMING || self.data.roaming)
            && [WDS_V4, WDS_V6, WDA_PORT]
                .iter()
                .all(|&port| self.clients.iter().any(|c| c.port == port))
    }

    /// From `tick`: the gate, the retries, the timeouts.
    pub(crate) fn data_tick(&mut self, p: &mut dyn Bus) {
        let now = self.now;
        if let Some((_, _, since)) = self.data.mode_txn
            && now.saturating_sub(since) >= ANSWER_MS
        {
            self.data.mode_txn = None;
            self.data.mode_done = Some(KERR_TIMED_OUT);
        }
        if let Some((_, _, since)) = self.data.apn_op
            && now.saturating_sub(since) >= ANSWER_MS
        {
            self.data.apn_op = None;
            self.data.apn_done = Some(KERR_TIMED_OUT);
        }
        if let Some((r, since)) = self.data.apn_listing
            && now.saturating_sub(since) >= ANSWER_MS
        {
            self.data.apn_listing = None; // the list never came: the change itself went through
            self.data.apn_done = Some(r);
        }
        if !self.data_allowed() {
            if self.data.bearer != data::OFF {
                p.log(format_args!("wds: data not allowed now; bearer off"));
                self.bearer_down(p);
                self.data.bearer = data::OFF;
            }
            self.data.retry_at = 0;
            self.data.backoff = 0;
        } else if self.data.bearer == data::CONNECTING
            && now.saturating_sub(self.data.since) >= BRINGUP_MS
        {
            p.log(format_args!("wds: bring-up timed out"));
            self.bearer_failed(p);
        } else if matches!(self.data.bearer, data::OFF | data::FAILED) && now >= self.data.retry_at
        {
            self.bearer_up(p);
        }
        self.data_status();
    }

    fn bearer_up(&mut self, p: &mut dyn Bus) {
        p.log(format_args!(
            "wds: bringing data up (profile {})",
            self.data.profile
        ));
        self.data.bearer = data::CONNECTING;
        self.data.since = self.now;
        match self.data.format {
            Some((_, true)) => (0..2).for_each(|i| self.family_next(p, i)),
            Some((_, false)) => {} // the answer starts the families
            None => self.data_format(p),
        }
    }

    /// DPM Open Port once per generation, where the modem has DPM; then WDA Set Data Format.
    fn data_format(&mut self, p: &mut dyn Bus) {
        match self.data.dpm {
            Some((_, false)) => return, // its answer goes on
            Some((_, true)) => {}
            None => {
                let txn = self.port_request(p, DPM_PORT, dpm::OPEN_PORT, &dpm::OPEN, false);
                if txn.is_some() {
                    self.data.dpm = txn.map(|t| (t, false));
                    return;
                }
            }
        }
        let format = self.port_request(p, WDA_PORT, wda::SET_DATA_FORMAT, &wda::DATA_FORMAT, true);
        self.data.format = format.map(|txn| (txn, false));
    }

    /// The family's next request: bind and set its family once per generation, then Start Network.
    fn family_next(&mut self, p: &mut dyn Bus, i: usize) {
        let f = self.data.fam[i];
        let (step, id, tlvs) = match f.step {
            Step::Idle | Step::Failed if !f.prepared => {
                (Step::Bind, wds::BIND_MUX_DATA_PORT, wds::bind_mux())
            }
            Step::Bind => (Step::Family, wds::SET_IP_FAMILY, wds::ip_family(family(i))),
            Step::Idle | Step::Failed | Step::Family => (
                Step::Start,
                wds::START_NETWORK,
                wds::start(family(i), self.data.profile),
            ),
            Step::Start => (
                Step::Settings,
                wds::GET_CURRENT_SETTINGS,
                wds::current_settings(),
            ),
            Step::Settings | Step::Up => return,
        };
        match self.port_request(p, port(i), id, &refs(&tlvs), false) {
            Some(txn) => self.data.fam[i] = Family { step, txn, ..f },
            None => self.family_failed(p, i, None),
        }
    }

    fn family_failed(&mut self, p: &mut dyn Bus, i: usize, reason: Option<(u8, u16)>) {
        if let Some(r) = reason {
            self.data.reason = r;
        }
        if let Some(h) = self.data.fam[i].handle.take() {
            self.port_request(p, port(i), wds::STOP_NETWORK, &refs(&wds::stop(h)), true);
        }
        self.data.fam[i].step = Step::Failed;
        p.log(format_args!(
            "wds: IPv{} not up (reason {:?})",
            family(i),
            reason
        ));
        self.bearer_check(p);
    }

    /// Both families answered: up with what came up, else failed.
    fn bearer_check(&mut self, p: &mut dyn Bus) {
        let steps = self.data.fam.map(|f| f.step);
        if self.data.bearer != data::CONNECTING
            || steps
                .iter()
                .any(|s| matches!(s, Step::Bind | Step::Family | Step::Start | Step::Settings))
        {
            return;
        }
        if steps.contains(&Step::Up) {
            self.data.bearer = data::UP;
            self.data.backoff = 0;
            self.data.reason = (0, 0);
            p.log(format_args!(
                "wds: data up (IPv4 {}, IPv6 {})",
                steps[0] == Step::Up,
                steps[1] == Step::Up
            ));
        } else {
            self.bearer_failed(p);
        }
    }

    /// Down, then tried again after the backoff.
    fn bearer_failed(&mut self, p: &mut dyn Bus) {
        self.bearer_down(p);
        self.data.bearer = data::FAILED;
        self.data.backoff = (self.data.backoff * 2).clamp(RETRY_MS, RETRY_MAX_MS);
        self.data.retry_at = self.now.saturating_add(self.data.backoff);
        p.log(format_args!(
            "wds: data failed; again in {} ms",
            self.data.backoff
        ));
    }

    /// Down now, and up again at once (a new profile).
    fn bearer_restart(&mut self, p: &mut dyn Bus) {
        if matches!(self.data.bearer, data::UP | data::CONNECTING) {
            self.bearer_down(p);
            self.data.bearer = data::OFF;
        }
        self.data.retry_at = 0;
        self.data.backoff = 0;
    }

    /// Every family's call stopped (a late Start Network answer is stopped when it comes); a data format still
    /// unanswered goes again with the next try.
    fn bearer_down(&mut self, p: &mut dyn Bus) {
        if self.data.format.is_some_and(|f| !f.1) {
            self.data.format = None;
        }
        if self.data.dpm.is_some_and(|d| !d.1) {
            self.data.dpm = None;
        }
        for i in 0..2 {
            if let Some(h) = self.data.fam[i].handle.take() {
                self.port_request(p, port(i), wds::STOP_NETWORK, &refs(&wds::stop(h)), true);
            }
            let f = &mut self.data.fam[i];
            *f = Family {
                prepared: f.prepared,
                ..Family::default()
            };
        }
    }

    /// A WDS or WDA message on one of our ports.
    pub(crate) fn data_message(&mut self, p: &mut dyn Bus, port_: u32, m: &qmi::Msg) {
        if m.ty == qmi::INDICATION {
            let i = usize::from(port_ == WDS_V6);
            if m.id == wds::PACKET_STATUS_IND
                && port_ != WDA_PORT
                && wds::disconnected(m)
                && matches!(self.data.fam[i].step, Step::Settings | Step::Up)
            {
                self.data.reason = wds::end_reason(m).unwrap_or_default();
                p.log(format_args!(
                    "wds: IPv{} dropped (reason {:?}); bearer down",
                    family(i),
                    self.data.reason
                ));
                self.data.fam[i].handle = None; // the modem ended it
                self.bearer_failed(p);
            }
            self.data_status();
            return;
        }
        if port_ == DPM_PORT {
            if m.id == dpm::OPEN_PORT && self.data.dpm.is_some_and(|d| d.0 == m.txn) {
                // refused too (e.g. already open): WDA's answer decides
                p.log(format_args!("dpm: open port {:?}", m.result()));
                self.data.dpm = Some((m.txn, true));
                if self.data.bearer == data::CONNECTING {
                    self.data_format(p);
                }
            }
            self.data_status();
            return;
        }
        if port_ == WDA_PORT {
            if m.id == wda::SET_DATA_FORMAT && self.data.format.is_some_and(|f| f.0 == m.txn) {
                if m.result() == Some(Ok(())) {
                    p.log(format_args!("wda: raw IP, QMAP"));
                    self.data.format = Some((m.txn, true));
                    if self.data.bearer == data::CONNECTING {
                        (0..2).for_each(|i| self.family_next(p, i));
                    }
                } else {
                    p.log(format_args!("wda: data format refused {:?}", m.result()));
                    self.data.format = None;
                    if self.data.bearer == data::CONNECTING {
                        self.bearer_failed(p);
                    }
                }
            }
            self.data_status();
            return;
        }
        if port_ == WDS_V4 && self.profile_answer(p, m) {
            self.data_status();
            return;
        }
        let i = usize::from(port_ == WDS_V6);
        let f = self.data.fam[i];
        let ok = m.result() == Some(Ok(()));
        let ours = f.txn == m.txn
            && matches!(
                (f.step, m.id),
                (Step::Bind, wds::BIND_MUX_DATA_PORT)
                    | (Step::Family, wds::SET_IP_FAMILY)
                    | (Step::Start, wds::START_NETWORK)
                    | (Step::Settings, wds::GET_CURRENT_SETTINGS)
            );
        if !ours {
            // a call the bearer no longer wants (torn down while it started): stop it
            if m.id == wds::START_NETWORK
                && ok
                && let Some(h) = wds::handle(m)
                && f.handle != Some(h)
            {
                self.port_request(p, port_, wds::STOP_NETWORK, &refs(&wds::stop(h)), true);
            }
            return;
        }
        let no_effect = m.result() == Some(Err(QMI_NO_EFFECT));
        match f.step {
            Step::Bind | Step::Family if ok || no_effect => {
                if f.step == Step::Family {
                    self.data.fam[i].prepared = true;
                }
                self.family_next(p, i);
            }
            Step::Start if ok => {
                self.data.fam[i].handle = wds::handle(m);
                self.family_next(p, i);
            }
            Step::Settings => match wds::settings(m, family(i)).filter(|_| ok) {
                Some(s) => {
                    self.data.fam[i].settings = s;
                    self.data.fam[i].step = Step::Up;
                    self.bearer_check(p);
                }
                None => self.family_failed(p, i, None),
            },
            _ => self.family_failed(p, i, wds::end_reason(m).or(Some((0, 0)))),
        }
        self.data_status();
    }

    /// WDS (re)appeared: its calls and bindings are gone, the profiles are read again.
    pub(crate) fn wds_up(&mut self, p: &mut dyn Bus) {
        if self.data.bearer != data::OFF {
            for f in &mut self.data.fam {
                f.handle = None;
            }
            self.bearer_failed(p);
            self.data.retry_at = self.now;
        }
        for f in &mut self.data.fam {
            f.prepared = false;
        }
        self.profiles_refresh(p);
        self.data_status();
    }

    /// WDA (re)appeared: the data format goes again.
    pub(crate) fn wda_up(&mut self) {
        self.data.format = None;
    }

    /// DPM (re)appeared: the port opens again.
    pub(crate) fn dpm_up(&mut self) {
        self.data.dpm = None;
    }

    /// NAS is up: the user's mode, if it isn't the modem's own.
    pub(crate) fn nas_mode(&mut self, p: &mut dyn Bus) {
        self.data.mode_applied = None;
        if self.data.mode != data::MODE_AUTO && self.data.mode_txn.is_none() {
            self.apply_mode(p);
        }
    }

    fn profiles_refresh(&mut self, p: &mut dyn Bus) {
        self.port_request(
            p,
            WDS_V4,
            wds::GET_DEFAULT_PROFILE,
            &refs(&wds::default_profile()),
            false,
        );
        self.data.list_txn =
            self.port_request(p, WDS_V4, wds::GET_PROFILE_LIST, &refs(&wds::list()), false);
        self.data.reads.clear();
    }

    /// The profile requests' answers (on the IPv4 client): true if it was one.
    fn profile_answer(&mut self, p: &mut dyn Bus, m: &qmi::Msg) -> bool {
        let ok = m.result() == Some(Ok(()));
        match m.id {
            wds::GET_DEFAULT_PROFILE => {
                if ok {
                    self.data.default_profile = wds::default_index(m);
                }
            }
            wds::GET_PROFILE_LIST if self.data.list_txn == Some(m.txn) => {
                self.data.list_txn = None;
                self.data.loading.clear();
                if ok {
                    self.data.reads = wds::listed(m)
                        .into_iter()
                        .take(data::MAX_APNS)
                        .map(|id| (0, id))
                        .collect();
                }
                self.profile_read_next(p);
            }
            wds::GET_PROFILE_SETTINGS => {
                let Some(k) = self.data.reads.iter().position(|r| r.0 == m.txn) else {
                    return true;
                };
                let (_, id) = self.data.reads.remove(k);
                if let Some(pr) = wds::profile(m, id).filter(|_| ok) {
                    self.data.loading.push(pr);
                }
                self.profile_read_next(p);
            }
            wds::CREATE_PROFILE | wds::MODIFY_PROFILE | wds::DELETE_PROFILE => {
                let Some((_, op, _)) = self.data.apn_op.filter(|o| o.0 == m.txn) else {
                    return true;
                };
                self.data.apn_op = None;
                let r = match (op, m.result()) {
                    (ApnOp::Save(0), Some(Ok(()))) => {
                        wds::created(m).map_or(KERR_ARGUMENT, i32::from)
                    }
                    (ApnOp::Save(id), Some(Ok(()))) => i32::from(id),
                    (ApnOp::Delete(_), Some(Ok(()))) => 0,
                    (ApnOp::Save(_), _) => KERR_ARGUMENT,
                    (ApnOp::Delete(_), Some(Err(e))) => -1000 - i32::from(e),
                    (ApnOp::Delete(_), None) => -20,
                };
                p.log(format_args!("wds: profile {:?} -> {r}", op));
                // the profile the bearer uses changed or went: it restarts (on the default after a delete)
                match op {
                    ApnOp::Delete(id) if r == 0 && self.data.profile == id => {
                        self.data.profile = 0;
                        self.bearer_restart(p);
                    }
                    ApnOp::Save(id) if r > 0 && id != 0 && self.selected(id) => {
                        self.bearer_restart(p);
                    }
                    _ => {}
                }
                if ok {
                    self.profiles_refresh(p);
                }
                if self.data.list_txn.is_some() {
                    self.data.apn_listing = Some((r, self.now));
                } else {
                    self.data.apn_done = Some(r);
                }
            }
            _ => return false,
        }
        true
    }

    /// The next profile's settings, one at a time: 16 at once would push the bearer's own requests out of the WDS
    /// client's pending list (it keeps 16); when none is left, the list is complete.
    fn profile_read_next(&mut self, p: &mut dyn Bus) {
        while let Some(&(_, id)) = self.data.reads.first() {
            let sent = self.port_request(
                p,
                WDS_V4,
                wds::GET_PROFILE_SETTINGS,
                &refs(&wds::profile_id(id)),
                false,
            );
            match sent {
                Some(txn) => {
                    self.data.reads[0].0 = txn;
                    return;
                }
                None => {
                    self.data.reads.remove(0);
                }
            }
        }
        self.profiles_loaded(p);
    }

    /// The bearer uses this profile (0 = the default).
    fn selected(&self, id: u8) -> bool {
        self.data.profile == id || (self.data.profile == 0 && self.data.default_profile == Some(id))
    }

    /// Every profile read: they replace the list; a selected profile that is gone selects the default.
    fn profiles_loaded(&mut self, p: &mut dyn Bus) {
        if !self.data.reads.is_empty() || self.data.list_txn.is_some() {
            return;
        }
        let mut loaded = core::mem::take(&mut self.data.loading);
        loaded.sort_by_key(|pr| pr.id);
        self.data.profiles = loaded;
        self.data.profiles_read = true;
        if let Some((r, _)) = self.data.apn_listing.take() {
            self.data.apn_done = Some(r);
        }
        let profile = self.data.profile;
        if profile != 0 && !self.data.profiles.iter().any(|pr| pr.id == profile) {
            p.log(format_args!(
                "wds: profile {profile} is gone; the default instead"
            ));
            self.data.profile = 0;
            self.bearer_restart(p);
        }
    }

    /// `status.data` from the bearer.
    pub(crate) fn data_status(&mut self) {
        let d = &self.data;
        let up = |i: usize| d.bearer == data::UP && d.fam[i].step == Step::Up;
        self.status.data = Some(DataStatus {
            bearer: d.bearer,
            v4: up(0),
            v6: up(1),
            enabled: d.enabled,
            roaming: d.roaming,
            mode: d.mode_applied.unwrap_or(d.mode),
            reason: d.reason.1,
            reason_type: d.reason.0,
            profile: d.profile,
        });
    }
}
