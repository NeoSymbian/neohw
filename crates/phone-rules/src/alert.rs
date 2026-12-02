// SPDX-License-Identifier: Apache-2.0
//! MODEMD's alert policy (modem-ipc 2.10 `ALERT_POLICY`; docs neoui-shell/top-panel.md, "Do not disturb"): whether an
//! incoming call rings and vibrates, and whether a new message buzzes. Do not disturb holds both; with its exception on
//! (`notify.dndfav`), calls from favourites and repeat callers (a second call from the same number within
//! [`REPEAT_MS`]) still ring. Favourites are known only as [`known_key`] hashes the Phone app sends. A call holds
//! still until its number arrives, then is decided once.

use crate::block::known_key;
use alloc::vec::Vec;

/// A second call from the same number within this time is a repeat caller.
pub const REPEAT_MS: u64 = 15 * 60 * 1000;
/// Most remembered recent callers.
const MAX_RECENT: usize = 32;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Alerts {
    dnd: bool,
    exceptions: bool,
    /// UTC second Do not disturb ends at (0 = until turned off)
    until: i64,
    /// [`known_key`] of every favourite number, sorted
    favourites: Vec<u32>,
    /// shortcut: in memory only, so a MODEMD restart forgets who called in the last 15 min; persist if it matters
    recent: Vec<(u32, u64)>,
    /// call ID, from a favourite or a repeat caller
    decided: Vec<(u8, bool)>,
}

impl Alerts {
    /// The Phone app's push: Do not disturb, its exception, its end (UTC second, 0 = none), the favourites' keys.
    pub fn set(&mut self, dnd: bool, exceptions: bool, until: i64, mut favourites: Vec<u32>) {
        favourites.sort_unstable();
        favourites.dedup();
        favourites.truncate(crate::block::MAX_KNOWN);
        (self.dnd, self.exceptions, self.until, self.favourites) =
            (dnd, exceptions, until, favourites);
    }

    /// Do not disturb at this UTC second.
    #[must_use]
    pub fn dnd(&self, utc_s: i64) -> bool {
        self.dnd && (self.until == 0 || utc_s < self.until)
    }

    /// A ringing or waiting call: `number_known` once its number (or its hidden presentation) arrived. Decided the
    /// first time it is known; every incoming call counts for the repeat rule, Do not disturb on or off.
    pub fn observe(&mut self, id: u8, number: &str, number_known: bool, now_ms: u64) {
        if !number_known || self.decided.iter().any(|d| d.0 == id) {
            return;
        }
        self.recent
            .retain(|r| now_ms.saturating_sub(r.1) < REPEAT_MS);
        let key = known_key(number);
        let special = key.is_some_and(|k| {
            self.favourites.binary_search(&k).is_ok() || self.recent.iter().any(|r| r.0 == k)
        });
        if let Some(k) = key {
            if self.recent.len() == MAX_RECENT {
                self.recent.remove(0);
            }
            self.recent.push((k, now_ms));
        }
        self.decided.push((id, special));
    }

    /// Forget the calls that stopped ringing.
    pub fn retain(&mut self, ringing: impl Fn(u8) -> bool) {
        self.decided.retain(|d| ringing(d.0));
    }

    /// Whether this call may ring and vibrate (an undecided one holds under Do not disturb).
    #[must_use]
    pub fn call_alerts(&self, id: u8, utc_s: i64) -> bool {
        !self.dnd(utc_s) || (self.exceptions && self.decided.iter().any(|d| d.0 == id && d.1))
    }

    /// Under Do not disturb with its exception, a call whose number hasn't arrived: whether it alerts isn't known yet.
    #[must_use]
    pub fn undecided(&self, id: u8, utc_s: i64) -> bool {
        self.dnd(utc_s) && self.exceptions && !self.decided.iter().any(|d| d.0 == id)
    }

    /// Whether a new message may buzz and chime.
    #[must_use]
    pub fn message_alerts(&self, utc_s: i64) -> bool {
        !self.dnd(utc_s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    const MIN: u64 = 60 * 1000;

    fn dnd(exceptions: bool, favourites: &[&str]) -> Alerts {
        let mut a = Alerts::default();
        let keys = favourites.iter().filter_map(|n| known_key(n)).collect();
        a.set(true, exceptions, 0, keys);
        a
    }

    #[test]
    fn everything_alerts_without_dnd() {
        let mut a = Alerts::default();
        assert!(a.call_alerts(1, 0), "undecided");
        a.observe(1, "+37491000001", true, 0);
        assert!(a.call_alerts(1, 0));
        assert!(a.message_alerts(0));
    }

    #[test]
    fn dnd_holds_strangers_and_messages() {
        let mut a = dnd(true, &["+37491000002"]);
        assert!(!a.call_alerts(1, 0), "before its number arrives");
        a.observe(1, "", false, 0);
        assert!(!a.call_alerts(1, 0));
        a.observe(1, "+37491000001", true, 0);
        assert!(!a.call_alerts(1, 0));
        assert!(!a.message_alerts(0));
    }

    #[test]
    fn favourites_ring_through_dnd_only_with_the_exception() {
        let mut a = dnd(true, &["+374 91 000002"]);
        a.observe(1, "091000002", true, 0);
        assert!(a.call_alerts(1, 0));
        let mut b = dnd(false, &["+37491000002"]);
        b.observe(1, "+37491000002", true, 0);
        assert!(!b.call_alerts(1, 0));
    }

    #[test]
    fn a_repeat_caller_within_15_minutes_rings() {
        let mut a = Alerts::default();
        // the first call came before DND went on: it still counts
        a.observe(1, "+37491000001", true, 0);
        a.retain(|_| false);
        a.set(true, true, 0, vec![]);
        a.observe(2, "+37491000001", true, 14 * MIN);
        assert!(a.call_alerts(2, 0));
        // a third, 14 min after the second: the second counts
        a.retain(|_| false);
        a.observe(3, "+37491000001", true, 28 * MIN);
        assert!(a.call_alerts(3, 0));
        a.retain(|_| false);
        a.observe(4, "+37491000001", true, 43 * MIN);
        assert!(!a.call_alerts(4, 0), "15 min since the last one");
    }

    #[test]
    fn hidden_callers_are_never_special() {
        let mut a = dnd(true, &[]);
        a.observe(1, "", true, 0);
        a.retain(|_| false);
        a.observe(2, "", true, MIN);
        assert!(!a.call_alerts(2, 0));
    }

    #[test]
    fn a_call_is_decided_once_and_forgotten_when_it_stops() {
        let mut a = dnd(true, &[]);
        a.observe(1, "+37491000001", true, 0);
        // the same call seen again isn't its own repeat
        a.observe(1, "+37491000001", true, MIN);
        assert!(!a.call_alerts(1, 0));
        a.retain(|id| id != 1);
        a.observe(1, "+37491000001", true, 2 * MIN);
        assert!(a.call_alerts(1, 0), "a new call with a reused ID");
    }

    #[test]
    fn a_call_is_undecided_only_while_its_exception_could_still_apply() {
        let mut a = dnd(true, &["+37491000002"]);
        assert!(a.undecided(1, 0));
        a.observe(1, "+37491000002", true, 0);
        assert!(!a.undecided(1, 0));
        assert!(
            !dnd(false, &[]).undecided(1, 0),
            "no exception: held whatever the number"
        );
        assert!(
            !Alerts::default().undecided(1, 0),
            "no DND: rings whatever the number"
        );
    }

    #[test]
    fn dnd_ends_at_its_time_and_follows_a_new_push() {
        let mut a = Alerts::default();
        a.set(true, true, 100, vec![]);
        a.observe(1, "+37491000001", true, 0);
        assert!(!a.call_alerts(1, 99));
        assert!(a.call_alerts(1, 100));
        assert!(a.message_alerts(100));
        a.set(true, true, 0, vec![]);
        assert!(!a.call_alerts(1, 100));
        a.set(false, true, 0, vec![]);
        assert!(a.call_alerts(1, 100), "turned off while it rings");
    }
}
