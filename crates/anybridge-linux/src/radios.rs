//! Wi-Fi and Bluetooth radio state, and switching them on (never off).
//!
//! State comes from rfkill (sysfs, works with any network stack) refined by NetworkManager's
//! "wireless enabled" switch and BlueZ's adapter power. Switching on prefers the same services
//! (so their saved state agrees) and falls back to `/dev/rfkill`, which systemd makes
//! writable for the user logged in at the seat.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RadioState {
    /// No such radio on this computer, or anybridge is configured not to use it.
    Absent,
    On,
    /// Switched off in software: can be switched on from here.
    Off,
    /// Off by a hardware switch or firmware setting: only the user can change that.
    Blocked,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Radios {
    pub wifi: RadioState,
    pub bluetooth: RadioState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Radio {
    Wifi,
    Bluetooth,
}

impl Radio {
    pub fn parse(s: &str) -> Result<Radio> {
        match s.to_ascii_lowercase().as_str() {
            "wifi" | "wi-fi" | "wlan" => Ok(Radio::Wifi),
            "bluetooth" | "bt" => Ok(Radio::Bluetooth),
            _ => bail!("unknown radio {s:?} (expected wifi or bluetooth)"),
        }
    }
    fn rfkill_type(self) -> (&'static str, u8) {
        match self {
            Radio::Wifi => ("wlan", 1),
            Radio::Bluetooth => ("bluetooth", 2),
        }
    }
}

/// rfkill switches of one type: (any present, any fully unblocked, all hard-blocked).
#[derive(Debug, Default, PartialEq)]
struct Rfkill {
    present: bool,
    unblocked: bool,
    hard: bool,
}

fn read_rfkill(root: &Path, kind: &str) -> Rfkill {
    let mut r = Rfkill::default();
    let mut all_hard = true;
    let Ok(dir) = std::fs::read_dir(root) else { return r };
    for e in dir.flatten() {
        let p = e.path();
        let read = |f: &str| std::fs::read_to_string(p.join(f)).map(|s| s.trim().to_string()).unwrap_or_default();
        if read("type") != kind {
            continue;
        }
        r.present = true;
        let (soft, hard) = (read("soft") == "1", read("hard") == "1");
        if !soft && !hard {
            r.unblocked = true;
        }
        all_hard &= hard;
    }
    r.hard = r.present && all_hard;
    r
}

const RFKILL_SYSFS: &str = "/sys/class/rfkill";

/// Reads radio state; keeps D-Bus connections between calls.
pub struct Monitor {
    use_bluetooth: bool,
    system: Option<zbus::Connection>,
}

impl Monitor {
    pub fn new(use_bluetooth: bool) -> Self {
        Monitor { use_bluetooth, system: None }
    }

    async fn bus(&mut self) -> Option<zbus::Connection> {
        if self.system.is_none() {
            self.system = zbus::Connection::system().await.ok();
        }
        self.system.clone()
    }

    pub async fn read(&mut self) -> Radios {
        let root = Path::new(RFKILL_SYSFS);
        let bus = self.bus().await;

        let w = read_rfkill(root, "wlan");
        let wifi = if !w.present {
            RadioState::Absent
        } else if w.hard {
            RadioState::Blocked
        } else if !w.unblocked {
            RadioState::Off
        } else {
            // NetworkManager can have wireless switched off without an rfkill block.
            match &bus {
                Some(b) if get_bool(b, NM, NM_PATH, NM, "WirelessEnabled").await == Some(false) => RadioState::Off,
                _ => RadioState::On,
            }
        };

        let bluetooth = if !self.use_bluetooth {
            RadioState::Absent
        } else {
            let b = read_rfkill(root, "bluetooth");
            let powered = match &bus {
                Some(bus) => bluez_powered(bus).await,
                None => None,
            };
            if !b.present && powered.is_none() {
                RadioState::Absent
            } else if b.hard {
                RadioState::Blocked
            } else if b.present && !b.unblocked {
                RadioState::Off
            } else {
                match powered {
                    Some(true) => RadioState::On,
                    // Unblocked but bluetoothd isn't running or the adapter is powered off.
                    _ => RadioState::Off,
                }
            }
        };
        Radios { wifi, bluetooth }
    }
}

const NM: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";

const PROPS: &str = "org.freedesktop.DBus.Properties";

async fn get_bool(bus: &zbus::Connection, dest: &str, path: &str, iface: &str, prop: &str) -> Option<bool> {
    let reply = bus.call_method(Some(dest), path, Some(PROPS), "Get", &(iface, prop)).await.ok()?;
    let v: zbus::OwnedVariant = reply.body().deserialize().ok()?;
    bool::try_from(v).ok()
}

async fn set_bool(bus: &zbus::Connection, dest: &str, path: &str, iface: &str, prop: &str, value: bool) -> Result<()> {
    bus.call_method(Some(dest), path, Some(PROPS), "Set", &(iface, prop, zbus::Variant::Bool(value))).await?;
    Ok(())
}

type ManagedObjects = std::collections::HashMap<
    zbus::OwnedObjectPath,
    std::collections::HashMap<String, std::collections::HashMap<String, zbus::OwnedVariant>>,
>;

/// The first BlueZ adapter's object path.
async fn bluez_adapter(bus: &zbus::Connection) -> Option<String> {
    let reply = bus
        .call_method(Some(BLUEZ), "/", Some("org.freedesktop.DBus.ObjectManager"), "GetManagedObjects", &())
        .await
        .ok()?;
    let objs: ManagedObjects = reply.body().deserialize().ok()?;
    let mut paths: Vec<String> =
        objs.into_iter().filter(|(_, ifs)| ifs.contains_key(ADAPTER)).map(|(p, _)| p.to_string()).collect();
    paths.sort();
    paths.into_iter().next()
}

async fn bluez_powered(bus: &zbus::Connection) -> Option<bool> {
    let path = bluez_adapter(bus).await?;
    get_bool(bus, BLUEZ, &path, ADAPTER, "Powered").await
}

/// Clear the soft block on every switch of this type.
fn rfkill_unblock(radio: Radio) -> Result<()> {
    let (_, ty) = radio.rfkill_type();
    // struct rfkill_event { u32 idx; u8 type; u8 op; u8 soft; u8 hard; }, op 3 = CHANGE_ALL.
    let ev = [0u8, 0, 0, 0, ty, 3, 0, 0];
    let mut f = std::fs::OpenOptions::new().write(true).open("/dev/rfkill").context("cannot open /dev/rfkill")?;
    f.write_all(&ev).context("cannot write /dev/rfkill")?;
    Ok(())
}

/// Switch a radio on. There is deliberately no way to switch one off.
pub async fn enable(radio: Radio) -> Result<()> {
    let (kind, _) = radio.rfkill_type();
    let rf = read_rfkill(Path::new(RFKILL_SYSFS), kind);
    if rf.hard {
        bail!("turned off by a hardware switch or the firmware (BIOS) — switch it on there");
    }
    let bus = zbus::Connection::system().await.ok();
    match radio {
        Radio::Wifi => {
            if !rf.present {
                bail!("this computer has no Wi-Fi adapter");
            }
            let via_nm = match &bus {
                Some(b) => set_bool(b, NM, NM_PATH, NM, "WirelessEnabled", true).await,
                None => Err(anyhow::anyhow!("no system bus")),
            };
            if let Err(e) = via_nm {
                tracing::debug!("NetworkManager could not enable Wi-Fi ({e:#}); using rfkill");
                rfkill_unblock(radio)?;
            }
        }
        Radio::Bluetooth => {
            if rf.present && !rf.unblocked {
                rfkill_unblock(radio)?;
            }
            let bus = bus.context("cannot reach the system bus")?;
            // After an unblock the adapter takes a moment to (re)appear in BlueZ.
            let mut last = anyhow::anyhow!("no Bluetooth adapter (is bluetooth.service running?)");
            for _ in 0..20 {
                if let Some(path) = bluez_adapter(&bus).await {
                    match set_bool(&bus, BLUEZ, &path, ADAPTER, "Powered", true).await {
                        Ok(()) => return Ok(()),
                        Err(e) => last = e,
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            return Err(last.context("cannot power on Bluetooth"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn switch(root: &Path, n: &str, ty: &str, soft: &str, hard: &str) {
        let d = root.join(n);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("type"), format!("{ty}\n")).unwrap();
        std::fs::write(d.join("soft"), format!("{soft}\n")).unwrap();
        std::fs::write(d.join("hard"), format!("{hard}\n")).unwrap();
    }

    #[test]
    fn rfkill_states() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        assert_eq!(read_rfkill(r, "wlan"), Rfkill::default());
        switch(r, "rfkill0", "wlan", "1", "0");
        assert_eq!(read_rfkill(r, "wlan"), Rfkill { present: true, unblocked: false, hard: false });
        switch(r, "rfkill1", "wlan", "0", "0");
        assert_eq!(read_rfkill(r, "wlan"), Rfkill { present: true, unblocked: true, hard: false });
        switch(r, "rfkill2", "bluetooth", "0", "1");
        assert_eq!(read_rfkill(r, "bluetooth"), Rfkill { present: true, unblocked: false, hard: true });
    }

    #[test]
    fn parse_names() {
        assert_eq!(Radio::parse("Wi-Fi").unwrap(), Radio::Wifi);
        assert_eq!(Radio::parse("bt").unwrap(), Radio::Bluetooth);
        assert!(Radio::parse("nfc").is_err());
    }
}
