// SPDX-License-Identifier: Apache-2.0
//! QMI DPM (Data Port Mapper, service 0x2F): opens the IPA data port before WDA's data format (docs/hardware/modem.md
//! C10b). Message id, TLV and layout from libqmi's `qmi-service-dpm.json` (facts); the values are what ModemManager
//! sends for an IPA modem. Without it the modem refuses Set Data Format (QMI error 70, invalid operation).

pub const SERVICE: u32 = 0x2f;
pub const OPEN_PORT: u16 = 0x20;

/// Open Port's Hardware Data Ports (0x11): one port {endpoint type EMBEDDED, interface 1, the modem's rx endpoint =
/// the AP's AP_MODEM_TX (IPA ep 2), its tx endpoint = the AP's AP_MODEM_RX (ep 10)}, as u32s after a count byte.
pub const HW_PORTS: [u8; 17] = [1, 4, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 10, 0, 0, 0];

pub const OPEN: [(u8, &[u8]); 1] = [(0x11, &HW_PORTS)];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qmi::{Builder, Msg, REQUEST};

    #[test]
    fn one_embedded_hardware_port_on_the_ipa_endpoints() {
        let b = Builder::new(REQUEST, 1, OPEN_PORT)
            .tlv(OPEN[0].0, OPEN[0].1)
            .finish();
        let m = Msg::parse(&b).unwrap();
        let t = m.tlv(0x11).unwrap();
        let u = |i: usize| u32::from_le_bytes(t[1 + 4 * i..5 + 4 * i].try_into().unwrap());
        assert_eq!((t[0], u(0), u(1), u(2), u(3)), (1, 4, 1, 2, 10));
    }
}
