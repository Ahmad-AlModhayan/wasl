//! What this computer is, for the icon beside its name on the person's other devices: a laptop when
//! it has a battery of its own, a desktop otherwise and whenever the system can't say.

use wasl_proto::DeviceKind;

/// This computer's kind. Asked once, when the daemon starts.
pub fn this_computer() -> DeviceKind {
    if has_battery() {
        DeviceKind::Laptop
    } else {
        DeviceKind::Desktop
    }
}

#[cfg(windows)]
fn has_battery() -> bool {
    wasl_vfs_windows::power::has_battery().unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn has_battery() -> bool {
    battery_in(std::path::Path::new("/sys/class/power_supply"))
}

/// Whether a power supply listed in `dir` is this computer's battery. A mouse's or a headset's is
/// listed there too, with the scope `Device`.
#[cfg(any(target_os = "linux", test))]
fn battery_in(dir: &std::path::Path) -> bool {
    let is = |p: &std::path::Path, file: &str, value: &str| {
        std::fs::read_to_string(p.join(file)).is_ok_and(|s| s.trim() == value)
    };
    std::fs::read_dir(dir).is_ok_and(|supplies| {
        supplies
            .flatten()
            .map(|s| s.path())
            .any(|p| is(&p, "type", "Battery") && !is(&p, "scope", "Device"))
    })
}

#[cfg(target_os = "macos")]
fn has_battery() -> bool {
    std::process::Command::new("/usr/bin/pmset")
        .args(["-g", "batt"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("InternalBattery"))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn has_battery() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_computers_own_battery_makes_it_a_laptop() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!battery_in(&dir.path().join("none")));
        let supply = |name: &str, kind: &str, scope: Option<&str>| {
            let p = dir.path().join(name);
            std::fs::create_dir(&p).unwrap();
            std::fs::write(p.join("type"), format!("{kind}\n")).unwrap();
            if let Some(scope) = scope {
                std::fs::write(p.join("scope"), format!("{scope}\n")).unwrap();
            }
        };
        supply("AC", "Mains", None);
        supply("hidpp_battery_0", "Battery", Some("Device"));
        assert!(!battery_in(dir.path()), "a mouse's battery");
        supply("BAT0", "Battery", Some("System"));
        assert!(battery_in(dir.path()));
    }
}
