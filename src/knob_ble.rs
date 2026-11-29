pub use crate::platform::knob_ble::*;

pub(crate) const SERVICE_ID: u128 = 0xedd51a29_b9f2_449c_82e4_b84640dfc3af;
pub(crate) const RX_ID: u128 = 0xedd51a2a_b9f2_449c_82e4_b84640dfc3af;
pub(crate) const TX_ID: u128 = 0xedd51a2b_b9f2_449c_82e4_b84640dfc3af;
pub(crate) const MAX_CHUNK: usize = 244;
pub(crate) const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);
pub(crate) const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
