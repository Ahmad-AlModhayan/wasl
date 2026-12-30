//! Whether this computer has a battery of its own, for the daemon to say it is a laptop. Here
//! because this is the one crate where Win32 calls (`unsafe`) are allowed.

use std::io;

use windows::Win32::System::Power::{GetPwrCapabilities, SYSTEM_POWER_CAPABILITIES};

/// True when Windows reports a system battery that isn't a UPS: a UPS on USB is one of the system's
/// batteries too, marked as short term.
pub fn has_battery() -> io::Result<bool> {
    let mut caps = SYSTEM_POWER_CAPABILITIES::default();
    // SAFETY: `caps` is a live SYSTEM_POWER_CAPABILITIES the call writes.
    if !unsafe { GetPwrCapabilities(&raw mut caps) } {
        return Err(io::Error::last_os_error());
    }
    Ok(own_battery(&caps))
}

fn own_battery(caps: &SYSTEM_POWER_CAPABILITIES) -> bool {
    caps.SystemBatteriesPresent && !caps.BatteriesAreShortTerm
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ups_is_not_a_battery_of_its_own() {
        let caps = |present, short_term| SYSTEM_POWER_CAPABILITIES {
            SystemBatteriesPresent: present,
            BatteriesAreShortTerm: short_term,
            ..Default::default()
        };
        assert!(own_battery(&caps(true, false)), "a laptop");
        assert!(!own_battery(&caps(true, true)), "a desktop on a UPS");
        assert!(!own_battery(&caps(false, false)), "a desktop");
        has_battery().unwrap();
    }
}
