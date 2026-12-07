// SPDX-License-Identifier: Apache-2.0
//! QMI WDS (service 1): the data call and the 3GPP profiles (docs/hardware/modem.md C10b). Message ids, TLVs and
//! values from libqmi's `qmi-service-wds.json` and `qmi-enums-wds.h` (facts). Each WDS client carries one IP family:
//! bound to the QMAP mux, its family set, then Start Network; Get Current Settings gives the addresses.

use crate::qmi::Msg;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use modem_ipc::data;
use net::proto::{CellV4, CellV6};

pub const SERVICE: u32 = 1;
pub const START_NETWORK: u16 = 0x20;
pub const STOP_NETWORK: u16 = 0x21;
/// the Packet Service Status indication
pub const PACKET_STATUS_IND: u16 = 0x22;
pub const CREATE_PROFILE: u16 = 0x27;
pub const MODIFY_PROFILE: u16 = 0x28;
pub const DELETE_PROFILE: u16 = 0x29;
pub const GET_PROFILE_LIST: u16 = 0x2a;
pub const GET_PROFILE_SETTINGS: u16 = 0x2b;
pub const GET_CURRENT_SETTINGS: u16 = 0x2d;
pub const GET_DEFAULT_PROFILE: u16 = 0x49;
pub const SET_IP_FAMILY: u16 = 0x4d;
pub const BIND_MUX_DATA_PORT: u16 = 0xa2;

/// QmiWdsIpFamily
pub const V4: u8 = 4;
pub const V6: u8 = 6;
/// The QMAP mux id both clients bind: one PDN, one CellLink.
pub const MUX_ID: u8 = 1;
/// QmiWdsConnectionStatus DISCONNECTED
const DISCONNECTED: u8 = 1;
/// QmiWdsProfileType 3GPP
const PROFILE_3GPP: u8 = 0;
/// Get Current Settings' requested settings: DNS (bit 4), IP address (8), gateway (9), MTU (13), IP family (15).
const REQUESTED: u32 = 1 << 4 | 1 << 8 | 1 << 9 | 1 << 13 | 1 << 15;

pub type Tlvs = Vec<(u8, Vec<u8>)>;

/// Bind Mux Data Port: the IPA endpoint (0x10), the mux id (0x11), client type tethered (0x13), as ModemManager.
pub fn bind_mux() -> Tlvs {
    vec![
        (0x10, crate::wda::ENDPOINT.to_vec()),
        (0x11, vec![MUX_ID]),
        (0x13, 1u32.to_le_bytes().to_vec()),
    ]
}

/// Set IP Family (0x01).
pub fn ip_family(family: u8) -> Tlvs {
    vec![(0x01, vec![family])]
}

/// Start Network: the family preference (0x19) and the 3GPP profile (0x31); without one, no APN goes out and the
/// modem uses its default profile.
pub fn start(family: u8, profile: u8) -> Tlvs {
    let mut t = vec![(0x19, vec![family])];
    if profile != 0 {
        t.push((0x31, vec![profile]));
    }
    t
}

/// Stop Network (0x01 the packet data handle).
pub fn stop(handle: u32) -> Tlvs {
    vec![(0x01, handle.to_le_bytes().to_vec())]
}

pub fn current_settings() -> Tlvs {
    vec![(0x10, REQUESTED.to_le_bytes().to_vec())]
}

/// Start Network's packet data handle.
pub fn handle(m: &Msg) -> Option<u32> {
    m.u32(0x01)
}

/// Why a call failed or ended: (verbose type, reason) from TLV 0x11 {u16 type, i16 reason}, else (0, the call end
/// reason of 0x10).
pub fn end_reason(m: &Msg) -> Option<(u8, u16)> {
    if let Some(v) = m.tlv(0x11).filter(|v| v.len() >= 4) {
        return Some((v[0], u16::from_le_bytes([v[2], v[3]])));
    }
    let r = m.tlv(0x10).filter(|r| r.len() >= 2)?;
    Some((0, u16::from_le_bytes([r[0], r[1]])))
}

/// Packet Service Status indication: the call went down (TLV 0x01 {status, reconfiguration required}).
pub fn disconnected(m: &Msg) -> bool {
    m.tlv(0x01).and_then(|s| s.first()) == Some(&DISCONNECTED)
}

/// What Get Current Settings gave for one family: the addresses and the MTU.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub v4: Option<CellV4>,
    pub v6: Option<CellV6>,
    pub mtu: Option<u16>,
}

/// An IPv4 TLV (a little-endian u32 of the address) as its bytes in network order.
fn ip4(m: &Msg, t: u8) -> Option<[u8; 4]> {
    m.u32(t).map(u32::to_be_bytes)
}

/// An IPv6 TLV: 8 big-endian u16, i.e. the address's bytes in order, then (`prefixed`) a prefix length.
fn ip6(m: &Msg, t: u8) -> Option<([u8; 16], u8)> {
    let v = m.tlv(t)?;
    Some((
        v.get(..16)?.try_into().ok()?,
        v.get(16).copied().unwrap_or(0),
    ))
}

/// Get Current Settings for `family`: IPv4 0x1E address, 0x20 gateway, 0x21 mask, 0x15/0x16 DNS; IPv6 0x25 address
/// and prefix, 0x26 gateway, 0x27/0x28 DNS; 0x29 the MTU. `None` without the family's address.
pub fn settings(m: &Msg, family: u8) -> Option<Settings> {
    let mtu = m.u32(0x29).and_then(|v| u16::try_from(v).ok());
    if family == V4 {
        let mask = m.u32(0x21).unwrap_or(u32::MAX);
        return Some(Settings {
            v4: Some(CellV4 {
                ip: ip4(m, 0x1e)?,
                prefix: mask.leading_ones() as u8,
                gateway: ip4(m, 0x20).unwrap_or_default(),
                dns: [
                    ip4(m, 0x15).unwrap_or_default(),
                    ip4(m, 0x16).unwrap_or_default(),
                ],
            }),
            v6: None,
            mtu,
        });
    }
    let (ip, prefix) = ip6(m, 0x25)?;
    let dns = |t| ip6(m, t).map(|d| d.0).unwrap_or_default();
    Some(Settings {
        v4: None,
        v6: Some(CellV6 {
            ip,
            prefix: prefix.min(128),
            gateway: ip6(m, 0x26).map(|g| g.0).unwrap_or_default(),
            dns: [dns(0x27), dns(0x28)],
        }),
        mtu,
    })
}

/// One of the modem's 3GPP profiles as Get Profile Settings gave it; the password only as "there is one".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Profile {
    pub id: u8,
    pub name: String,
    pub apn: String,
    pub user: String,
    pub auth: u8,
    pub ip: u8,
    pub has_password: bool,
}

/// Get Profile List / Get Default Profile Number: 3GPP profiles (0x10), embedded family.
pub fn list() -> Tlvs {
    vec![(0x10, vec![PROFILE_3GPP])]
}
pub fn default_profile() -> Tlvs {
    vec![(0x01, vec![PROFILE_3GPP, 0])]
}
/// Get Profile Settings and Delete Profile: the profile (0x01 {type, index}).
pub fn profile_id(id: u8) -> Tlvs {
    vec![(0x01, vec![PROFILE_3GPP, id])]
}

/// Get Profile List's indices: TLV 0x01 {u8 n, n x {type, index, u8 name length, name}}.
pub fn listed(m: &Msg) -> Vec<u8> {
    let mut out = Vec::new();
    let Some(t) = m.tlv(0x01) else { return out };
    let n = t.first().copied().unwrap_or(0);
    let mut at = 1;
    for _ in 0..n {
        let (Some(&ty), Some(&index), Some(&len)) = (t.get(at), t.get(at + 1), t.get(at + 2))
        else {
            break;
        };
        if ty == PROFILE_3GPP {
            out.push(index);
        }
        at += 3 + usize::from(len);
    }
    out
}

/// Get Default Profile Number's index (0x01).
pub fn default_index(m: &Msg) -> Option<u8> {
    m.u8(0x01)
}

/// Create Profile's new index (0x01 {type, index}).
pub fn created(m: &Msg) -> Option<u8> {
    m.tlv(0x01).and_then(|t| t.get(1)).copied()
}

/// Get Profile Settings: 0x10 name, 0x11 PDP type, 0x14 APN, 0x1B user, 0x1C password (only whether it is there),
/// 0x1D authentication. `None` for a PDP type other than IPv4, IPv6 or both (PPP, non-IP: no use to this bearer).
pub fn profile(m: &Msg, id: u8) -> Option<Profile> {
    let text = |t| {
        m.tlv(t)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default()
    };
    let ip = m.u8(0x11).unwrap_or(data::IP_V4V6);
    if !matches!(ip, data::IP_V4 | data::IP_V6 | data::IP_V4V6) {
        return None;
    }
    Some(Profile {
        id,
        name: text(0x10),
        apn: text(0x14),
        user: text(0x1b),
        auth: m.u8(0x1d).unwrap_or(0) & 3,
        ip,
        has_password: m.tlv(0x1c).is_some_and(|p| !p.is_empty()),
    })
}

/// Create Profile (`id` 0) or Modify Profile: the profile, name, PDP type, APN, user, authentication and (when
/// `Some`) the password. The caller wipes the returned bytes after sending them.
pub fn save(a: &modem_ipc::Apn) -> Tlvs {
    let mut t = if a.id == 0 {
        vec![(0x01, vec![PROFILE_3GPP])]
    } else {
        profile_id(a.id)
    };
    t.extend([
        (0x10, a.name.as_bytes().to_vec()),
        (0x11, vec![a.ip]),
        (0x14, a.apn.as_bytes().to_vec()),
        (0x1b, a.user.as_bytes().to_vec()),
        (0x1d, vec![a.auth]),
    ]);
    if let Some(p) = a.password {
        t.push((0x1c, p.as_bytes().to_vec()));
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qmi::{Builder, INDICATION, RESPONSE};

    fn msg(b: &[u8]) -> Msg<'_> {
        Msg::parse(b).unwrap()
    }

    #[test]
    fn v4_settings_in_network_order() {
        // 10.64.12.3/30 via 10.64.12.4, DNS 8.8.8.8 and 1.1.1.1, MTU 1430
        let b = Builder::new(RESPONSE, 1, GET_CURRENT_SETTINGS)
            .result(0)
            .u32(0x1e, 0x0a40_0c03)
            .u32(0x20, 0x0a40_0c04)
            .u32(0x21, 0xffff_fffc)
            .u32(0x15, 0x0808_0808)
            .u32(0x16, 0x0101_0101)
            .u32(0x29, 1430)
            .finish();
        let s = settings(&msg(&b), V4).unwrap();
        let v4 = s.v4.unwrap();
        assert_eq!(
            (v4.ip, v4.prefix, v4.gateway),
            ([10, 64, 12, 3], 30, [10, 64, 12, 4])
        );
        assert_eq!(v4.dns, [[8, 8, 8, 8], [1, 1, 1, 1]]);
        assert_eq!((s.v6, s.mtu), (None, Some(1430)));
        assert_eq!(settings(&msg(&b), V6), None);
    }

    #[test]
    fn v6_settings_and_prefix() {
        let mut a = [0u8; 17];
        a[..2].copy_from_slice(&[0x2a, 0x02]);
        a[15] = 1;
        a[16] = 64;
        let mut g = a;
        g[15] = 2;
        let mut d = [0u8; 16];
        d[..2].copy_from_slice(&[0x20, 0x01]);
        let b = Builder::new(RESPONSE, 1, GET_CURRENT_SETTINGS)
            .result(0)
            .tlv(0x25, &a)
            .tlv(0x26, &g)
            .tlv(0x27, &d)
            .finish();
        let v6 = settings(&msg(&b), V6).unwrap().v6.unwrap();
        assert_eq!(
            (&v6.ip[..2], v6.ip[15], v6.prefix),
            (&[0x2a, 0x02][..], 1, 64)
        );
        assert_eq!(
            (v6.gateway[15], &v6.dns[0][..2], v6.dns[1]),
            (2, &[0x20, 0x01][..], [0; 16])
        );
    }

    #[test]
    fn requests_carry_their_tlvs() {
        assert_eq!(
            bind_mux(),
            [
                (0x10, alloc::vec![4, 0, 0, 0, 1, 0, 0, 0]),
                (0x11, alloc::vec![1]),
                (0x13, alloc::vec![1, 0, 0, 0])
            ]
        );
        assert_eq!(start(V6, 0), [(0x19, alloc::vec![6])]);
        assert_eq!(
            start(V4, 3),
            [(0x19, alloc::vec![4]), (0x31, alloc::vec![3])]
        );
        assert_eq!(current_settings()[0].1, 0xa310u32.to_le_bytes());
        assert_eq!(stop(0x1234_5678)[0].1, [0x78, 0x56, 0x34, 0x12]);
    }

    #[test]
    fn end_reasons_and_disconnect() {
        let b = Builder::new(INDICATION, 0, PACKET_STATUS_IND)
            .tlv(0x01, &[1, 0])
            .tlv(0x11, &[6, 0, 33, 0])
            .finish();
        assert!(disconnected(&msg(&b)));
        assert_eq!(end_reason(&msg(&b)), Some((6, 33)));
        let b = Builder::new(RESPONSE, 2, START_NETWORK)
            .result(14)
            .tlv(0x10, &[0xd2, 0x07])
            .finish();
        assert_eq!(end_reason(&msg(&b)), Some((0, 2002)));
        let up = Builder::new(INDICATION, 0, PACKET_STATUS_IND)
            .tlv(0x01, &[2, 0])
            .finish();
        assert!(!disconnected(&msg(&up)));
    }

    #[test]
    fn profiles_list_settings_and_save() {
        let mut l = alloc::vec![2, 0, 1, 4];
        l.extend_from_slice(b"ucom");
        l.extend_from_slice(&[0, 3, 0]);
        let b = Builder::new(RESPONSE, 1, GET_PROFILE_LIST)
            .result(0)
            .tlv(0x01, &l)
            .finish();
        assert_eq!(listed(&msg(&b)), [1, 3]);
        let b = Builder::new(RESPONSE, 2, GET_PROFILE_SETTINGS)
            .result(0)
            .tlv(0x10, b"Work")
            .u8(0x11, 3)
            .tlv(0x14, b"internet")
            .tlv(0x1b, b"me")
            .tlv(0x1c, b"secret")
            .u8(0x1d, 2)
            .finish();
        let p = profile(&msg(&b), 3).unwrap();
        assert_eq!(
            (p.id, p.name.as_str(), p.apn.as_str(), p.user.as_str()),
            (3, "Work", "internet", "me")
        );
        assert_eq!((p.auth, p.ip, p.has_password), (2, 3, true));
        let ppp = Builder::new(RESPONSE, 3, GET_PROFILE_SETTINGS)
            .result(0)
            .u8(0x11, 1)
            .finish();
        assert_eq!(profile(&msg(&ppp), 4), None);
        let a = modem_ipc::Apn {
            id: 0,
            auth: data::AUTH_PAP,
            ip: data::IP_V4,
            name: "n",
            apn: "a",
            user: "",
            password: None,
            ..Default::default()
        };
        let t = save(&a);
        assert_eq!(t[0], (0x01, alloc::vec![0]));
        assert!(t.iter().all(|(k, _)| *k != 0x1c), "None keeps the password");
        let t = save(&modem_ipc::Apn {
            id: 5,
            password: Some(""),
            ..a
        });
        assert_eq!(t[0], (0x01, alloc::vec![0, 5]));
        assert_eq!(t.last(), Some(&(0x1c, alloc::vec![])));
        let c = Builder::new(RESPONSE, 4, CREATE_PROFILE)
            .result(0)
            .tlv(0x01, &[0, 7])
            .finish();
        assert_eq!(created(&msg(&c)), Some(7));
    }
}
