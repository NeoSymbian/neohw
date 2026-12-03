// SPDX-License-Identifier: Apache-2.0
//! The ADSP's SLIMbus service (QMI 0x301, version 1): on SDM845 the ADSP masters the audio SLIMbus, and the apps
//! processor's controller (the NGD, kernel `qcom_slim_ngd.cpp`) is its satellite. Before the kernel may touch the
//! NGD, the ADSP is told which instance and role (SELECT_INSTANCE: instance 0, the ADSP is master) and to power the
//! bus up (POWER: active). Facts from Linux `drivers/slimbus/qcom-ngd-ctrl.c` (reference only); docs fajita.md OP12c.

pub const SERVICE: u32 = 0x301;
pub const VERSION: u32 = 1;
pub const SELECT_INSTANCE: u16 = 0x20;
pub const POWER: u16 = 0x21;
/// `slimbus_mode_enum_type_v01`: the ADSP is the master
const MODE_MASTER: u32 = 2;
/// `slimbus_pm_enum_type_v01`
const PM_ACTIVE: u32 = 2;

/// SELECT_INSTANCE's TLVs: instance 0 (the audio bus), the mode
pub fn select_tlvs() -> [(u8, [u8; 4]); 2] {
    [
        (0x01, 0u32.to_le_bytes()),
        (0x10, MODE_MASTER.to_le_bytes()),
    ]
}

/// POWER's TLV: active
pub fn power_tlvs() -> [(u8, [u8; 4]); 1] {
    [(0x01, PM_ACTIVE.to_le_bytes())]
}
