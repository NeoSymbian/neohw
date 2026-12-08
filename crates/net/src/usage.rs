// SPDX-License-Identifier: Apache-2.0
//! The cellular data count (C10, NeoNet 1.2 USAGE): bytes counted once, at the cellular device, into one bucket per
//! calendar month of local time, newest first, at most [`USAGE_MONTHS`]. NEONET keeps them in
//! `C:\private\e0004001\usage.bin` ([`Usage::encode`]), written to a temporary file and renamed, so a cut never
//! loses the file.

use crate::proto::{USAGE_MONTHS, USAGE_SIZE, UsageMonth, decode_usage, encode_usage};
use alloc::vec::Vec;

/// Before this (2026-01-01 UTC) the clock is taken as not set yet: the month counted then moves to the real one once
/// the clock is set.
const CLOCK_SET: i64 = 1_767_225_600;

pub struct Usage {
    /// newest (the current month) first
    months: Vec<UsageMonth>,
    /// NEONET starts counted in this file: each [`Usage::load`] adds one.
    pub generation: u32,
    /// counted since the last [`Usage::encode`]
    pub dirty: bool,
}

impl Usage {
    /// From `usage.bin`'s bytes (`None`: no file). A missing or unreadable file starts again, its first month marked
    /// partial.
    pub fn load(file: Option<&[u8]>) -> Self {
        let decoded = file.and_then(|b| {
            let generation = u32::from_le_bytes(b.get(4..8)?.try_into().ok()?);
            let (months, n) = (b[0] == 1).then(|| decode_usage(&b[8..]))??;
            Some((months[..n].to_vec(), generation))
        });
        let (months, generation) = decoded.unwrap_or_default();
        Self {
            months,
            generation: generation.wrapping_add(1),
            dirty: true, // the new generation
        }
    }

    /// `usage.bin`: `{version 1, 0, 0, 0, generation (u32 LE)}`, then [`encode_usage`]'s record. Clears `dirty`.
    pub fn encode(&mut self) -> Vec<u8> {
        let mut rec = [0u8; USAGE_SIZE];
        let n = encode_usage(&self.months, &mut rec);
        let mut b = Vec::with_capacity(8 + n);
        b.extend_from_slice(&[1, 0, 0, 0]);
        b.extend_from_slice(&self.generation.to_le_bytes());
        b.extend_from_slice(&rec[..n]);
        self.dirty = false;
        b
    }

    /// The months, newest first, for [`encode_usage`].
    pub fn months(&self) -> &[UsageMonth] {
        &self.months
    }

    /// Count `rx` and `tx` bytes at `utc` (Unix seconds) with the local offset `offset` (seconds east). A new local
    /// month starts a new bucket; a clock that went back keeps counting into the current one. Call it with 0 bytes
    /// to roll the month over before showing it.
    pub fn add(&mut self, utc: i64, offset: i32, rx: u64, tx: u64) {
        let local = utc + i64::from(offset);
        let start = month_start(local) - i64::from(offset);
        match self.months.first_mut() {
            None => {
                self.months.push(UsageMonth {
                    start_utc: start,
                    offset,
                    partial: true, // counted from now, not from the month's start
                    ..UsageMonth::default()
                });
                self.dirty = true;
            }
            // counted while the clock was not set: that was this month
            Some(m) if m.start_utc < CLOCK_SET && utc >= CLOCK_SET => {
                (m.start_utc, m.offset, m.partial) = (start, offset, true);
                self.dirty = true;
            }
            Some(m) if month_start(local) > month_start(m.start_utc + i64::from(m.offset)) => {
                self.months.insert(
                    0,
                    UsageMonth {
                        start_utc: start,
                        offset,
                        ..UsageMonth::default()
                    },
                );
                self.months.truncate(USAGE_MONTHS);
                self.dirty = true;
            }
            Some(_) => {}
        }
        if rx | tx != 0 {
            let m = &mut self.months[0];
            m.rx = m.rx.saturating_add(rx);
            m.tx = m.tx.saturating_add(tx);
            self.dirty = true;
        }
    }
}

/// The start (seconds, same zone) of the calendar month holding `secs`.
fn month_start(secs: i64) -> i64 {
    let days = secs.div_euclid(86_400);
    let (y, m, _) = civil_from_days(days);
    days_from_civil(y, m, 1) * 86_400
}

// Howard Hinnant's day <-> civil date algorithms (proleptic Gregorian, days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from((m + 9) % 12);
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-07 12:00 UTC, and the 1st of the months around it (UTC).
    const DEC7: i64 = 1_796_644_800;
    const DEC1: i64 = 1_796_083_200;
    const NOV1: i64 = 1_793_491_200;
    const JAN1: i64 = 1_798_761_600;
    const YEREVAN: i32 = 4 * 3600;

    #[test]
    fn dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(days_from_civil(2026, 12, 1) * 86_400, DEC1);
        assert_eq!(days_from_civil(2027, 1, 1) * 86_400, JAN1);
        assert_eq!(month_start(DEC7), DEC1);
        assert_eq!(month_start(JAN1 - 1), DEC1);
        assert_eq!(civil_from_days(days_from_civil(2028, 2, 29)), (2028, 2, 29));
    }

    #[test]
    fn the_first_month_is_partial_and_counts() {
        let mut u = Usage::load(None);
        assert_eq!(u.generation, 1);
        u.add(DEC7, YEREVAN, 1000, 200);
        u.add(DEC7 + 60, YEREVAN, 1, 2);
        let m = u.months();
        assert_eq!(m.len(), 1);
        assert_eq!(
            m[0],
            UsageMonth {
                start_utc: DEC1 - i64::from(YEREVAN), // local midnight on the 1st
                offset: YEREVAN,
                partial: true,
                rx: 1001,
                tx: 202,
            }
        );
    }

    #[test]
    fn a_new_local_month_starts_a_bucket() {
        let mut u = Usage::load(None);
        u.add(DEC7, YEREVAN, 5, 5);
        // 2027-01-01 02:00 local is still 2026 in UTC: the local month counts
        u.add(JAN1 - 2 * 3600, YEREVAN, 7, 0);
        let m = u.months();
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].start_utc, JAN1 - i64::from(YEREVAN));
        assert!(!m[0].partial, "counted from its start");
        assert_eq!((m[0].rx, m[1].rx), (7, 5));
        // only USAGE_MONTHS are kept
        let mut t = JAN1;
        for _ in 0..10 {
            t += 31 * 86_400;
            u.add(t, YEREVAN, 1, 1);
        }
        assert_eq!(u.months().len(), USAGE_MONTHS);
    }

    #[test]
    fn a_clock_going_back_keeps_the_bucket() {
        let mut u = Usage::load(None);
        u.add(DEC7, 0, 10, 0);
        u.add(NOV1 + 3600, 0, 5, 0); // back a month (a wrong network time)
        assert_eq!(u.months().len(), 1);
        assert_eq!(u.months()[0].rx, 15);
        assert_eq!(u.months()[0].start_utc, DEC1);
        // a time zone change within the month neither
        u.add(DEC7, -5 * 3600, 1, 0);
        assert_eq!((u.months().len(), u.months()[0].rx), (1, 16));
    }

    #[test]
    fn an_unset_clock_moves_to_the_real_month() {
        let mut u = Usage::load(None);
        u.add(946_684_800, 0, 3, 0); // 2000-01-01: the clock not set yet
        u.add(DEC7, YEREVAN, 4, 0);
        assert_eq!(u.months().len(), 1);
        assert_eq!(u.months()[0].start_utc, DEC1 - i64::from(YEREVAN));
        assert_eq!(u.months()[0].rx, 7);
        assert!(u.months()[0].partial);
    }

    #[test]
    fn the_file_round_trips() {
        let mut u = Usage::load(None);
        u.add(DEC7 - 31 * 86_400, YEREVAN, 1 << 40, 9);
        u.add(DEC7, YEREVAN, 2, 3);
        assert!(u.dirty);
        let b = u.encode();
        assert!(!u.dirty);
        assert_eq!(b.len(), 8 + 4 + 2 * 32);
        assert_eq!(&b[..8], &[1, 0, 0, 0, 1, 0, 0, 0]);
        let v = Usage::load(Some(&b));
        assert_eq!(v.generation, 2, "a restart is counted");
        assert_eq!(v.months(), u.months());
        // a damaged file starts over (partial) instead of failing
        for bad in [&b[..7], &b[..20], &[2u8; 80][..]] {
            let w = Usage::load(Some(bad));
            assert_eq!((w.months().len(), w.generation), (0, 1));
        }
    }
}
