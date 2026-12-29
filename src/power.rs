// SPDX-License-Identifier: GPL-3.0-or-later
//! Is this machine running on battery?
//!
//! State comes from `/sys/class/power_supply`; the kernel's uevent socket says
//! when to look again, so nothing polls while the power is steady. A slow
//! fallback check covers systems where that socket is unavailable.

use std::fs;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{AddressFamily, RecvFlags, SocketFlags, SocketType, bind, netlink, recv, socket_with};

const FALLBACK: Duration = Duration::from_secs(60);

fn read(dir: &Path, name: &str) -> Option<String> {
    fs::read_to_string(dir.join(name))
        .ok()
        .map(|s| s.trim().to_owned())
}

/// Any online charger means mains power. Without one, a battery that is
/// discharging, or a charger known to be offline, means battery power.
/// Batteries of peripherals (mice, headsets) don't count.
pub fn on_battery(root: &Path) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    let (mut charger_offline, mut battery, mut discharging) = (false, false, false);
    for dir in entries.flatten().map(|e| e.path()) {
        if read(&dir, "scope").as_deref() == Some("Device") {
            continue;
        }
        match read(&dir, "type").as_deref() {
            Some("Mains" | "USB" | "Wireless") => match read(&dir, "online").as_deref() {
                Some("0") => charger_offline = true,
                Some(_) => return false,
                None => {}
            },
            Some("Battery") if read(&dir, "present").as_deref() != Some("0") => {
                battery = true;
                discharging |= read(&dir, "status").as_deref() == Some("Discharging");
            }
            _ => {}
        }
    }
    battery && (discharging || charger_offline)
}

pub struct Monitor {
    root: PathBuf,
    events: Option<OwnedFd>,
    fallback: Duration,
}

/// Where the power supplies are read from. The environment variable exists
/// for the integration tests.
pub fn root() -> PathBuf {
    std::env::var_os("GLYPHBG_POWER_DIR")
        .map_or_else(|| PathBuf::from("/sys/class/power_supply"), PathBuf::from)
}

/// The time between looks at the power supplies where nothing says when they
/// change, or `default`. The environment variable exists for the integration
/// tests.
pub fn poll_gap(default: Duration) -> Duration {
    std::env::var("GLYPHBG_POWER_POLL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(default, Duration::from_millis)
}

impl Monitor {
    pub fn from_env() -> Self {
        Self {
            root: root(),
            events: uevents().ok(),
            fallback: poll_gap(FALLBACK),
        }
    }

    pub fn on_battery(&self) -> bool {
        on_battery(&self.root)
    }

    /// Block until the power state may have changed.
    pub fn wait(&self) {
        let Some(fd) = &self.events else {
            std::thread::sleep(self.fallback);
            return;
        };
        let timeout = Timespec {
            tv_sec: self.fallback.as_secs() as _,
            tv_nsec: self.fallback.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return,
            Ok(_) => {}
            Err(_) => return std::thread::sleep(Duration::from_secs(1)),
        }
        // A replug sends a burst, and the battery's status trails the charger's.
        std::thread::sleep(Duration::from_millis(300));
        let mut buf = [0u8; 8192];
        while recv(fd, &mut buf[..], RecvFlags::DONTWAIT).is_ok() {}
    }
}

fn uevents() -> rustix::io::Result<OwnedFd> {
    let fd = socket_with(
        AddressFamily::NETLINK,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        Some(netlink::KOBJECT_UEVENT),
    )?;
    bind(&fd, &netlink::SocketAddrNetlink::new(0, 1))?;
    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supply(root: &Path, name: &str, files: &[(&str, &str)]) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        for (file, text) in files {
            fs::write(dir.join(file), format!("{text}\n")).unwrap();
        }
    }

    #[test]
    fn desktop_has_no_battery() {
        let t = tempfile::tempdir().unwrap();
        assert!(!on_battery(t.path()));
        assert!(!on_battery(&t.path().join("missing")));
    }

    #[test]
    fn follows_the_charger() {
        let t = tempfile::tempdir().unwrap();
        supply(t.path(), "AC", &[("type", "Mains"), ("online", "1")]);
        supply(t.path(), "BAT0", &[("type", "Battery"), ("status", "Full")]);
        assert!(!on_battery(t.path()));
        supply(t.path(), "AC", &[("online", "0")]);
        assert!(on_battery(t.path()));
    }

    #[test]
    fn any_online_charger_wins() {
        let t = tempfile::tempdir().unwrap();
        supply(t.path(), "AC", &[("type", "Mains"), ("online", "0")]);
        supply(t.path(), "ucsi1", &[("type", "USB"), ("online", "1")]);
        // A weak charger: plugged in, yet the battery still drains.
        supply(
            t.path(),
            "BAT0",
            &[("type", "Battery"), ("status", "Discharging")],
        );
        assert!(!on_battery(t.path()));
    }

    #[test]
    fn battery_without_a_charger_entry() {
        let t = tempfile::tempdir().unwrap();
        supply(
            t.path(),
            "BAT0",
            &[("type", "Battery"), ("status", "Discharging")],
        );
        assert!(on_battery(t.path()));
        supply(t.path(), "BAT0", &[("status", "Charging")]);
        assert!(!on_battery(t.path()));
    }

    #[test]
    fn ignores_peripherals() {
        let t = tempfile::tempdir().unwrap();
        supply(
            t.path(),
            "hidpp_battery_0",
            &[
                ("type", "Battery"),
                ("scope", "Device"),
                ("status", "Discharging"),
            ],
        );
        assert!(!on_battery(t.path()));
    }
}
