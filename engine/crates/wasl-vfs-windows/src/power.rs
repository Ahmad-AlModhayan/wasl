//! Whether this computer runs on a battery, for the daemon to say it is a laptop. Here because this
//! is the one crate where Win32 calls (`unsafe`) are allowed.

use std::io;

use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

/// `BatteryFlag` bit: no system battery.
const NO_BATTERY: u8 = 128;
/// `BatteryFlag` value: Windows can't tell.
const UNKNOWN: u8 = 255;

/// True when Windows reports a system battery; false also when it can't tell.
pub fn has_battery() -> io::Result<bool> {
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: `status` is a live SYSTEM_POWER_STATUS the call writes.
    unsafe { GetSystemPowerStatus(&raw mut status) }.map_err(io::Error::from)?;
    Ok(battery(status.BatteryFlag))
}

fn battery(flag: u8) -> bool {
    flag != UNKNOWN && flag & NO_BATTERY == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_battery_is_told_from_the_flag() {
        assert!(battery(0), "between low and high");
        assert!(battery(1 | 8), "high, charging");
        assert!(!battery(NO_BATTERY));
        assert!(!battery(UNKNOWN));
        has_battery().unwrap();
    }
}
