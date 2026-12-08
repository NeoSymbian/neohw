// SPDX-License-Identifier: Apache-2.0
//! QMI WDA (service 0x1A): the data format of the modem's IPA link (docs/hardware/modem.md C10b). Message id, TLVs and
//! values from libqmi's `qmi-service-wda.json` and `qmi-enums-wda.h`/`qmi-enums.h` (facts); raw IP with QMAP both
//! ways on the embedded endpoint, interface 1, as ModemManager sets up an IPA (QRTR) modem.

pub const SERVICE: u32 = 0x1a;
pub const SET_DATA_FORMAT: u16 = 0x20;

/// QmiDataEndpointType EMBEDDED and the IPA data interface: Set Data Format's and WDS Bind Mux Data Port's endpoint.
pub const ENDPOINT: [u8; 8] = [4, 0, 0, 0, 1, 0, 0, 0];

/// Set Data Format: link layer (0x11) raw IP (2), uplink (0x12) and downlink (0x13) aggregation QMAP (5), downlink
/// at most 32 datagrams (0x15) and 32768 bytes (0x16) per aggregate (ModemManager's defaults), the endpoint (0x17).
/// The kernel adds and strips the QMAP header (`qcom_ipa.cpp`, CellLink).
pub const DATA_FORMAT: [(u8, &[u8]); 6] = [
    (0x11, &[2, 0, 0, 0]),
    (0x12, &[5, 0, 0, 0]),
    (0x13, &[5, 0, 0, 0]),
    (0x15, &[32, 0, 0, 0]),
    (0x16, &[0, 0x80, 0, 0]),
    (0x17, &ENDPOINT),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qmi::{Builder, Msg, REQUEST};

    #[test]
    fn raw_ip_qmap_on_the_embedded_endpoint() {
        let mut b = Builder::new(REQUEST, 1, SET_DATA_FORMAT);
        for (t, v) in DATA_FORMAT {
            b = b.tlv(t, v);
        }
        let b = b.finish();
        let m = Msg::parse(&b).unwrap();
        assert_eq!(m.id, 0x20);
        assert_eq!(
            (m.u32(0x11), m.u32(0x12), m.u32(0x13)),
            (Some(2), Some(5), Some(5))
        );
        assert_eq!((m.u32(0x15), m.u32(0x16)), (Some(32), Some(32768)));
        assert_eq!(m.tlv(0x17), Some(&[4, 0, 0, 0, 1, 0, 0, 0][..]));
    }
}
