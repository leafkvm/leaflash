//! The USB bus as the flows see it: which Rockchip devices are there and
//! in what mode, read only from what the OS cached when they enumerated,
//! and the two ways to talk to one (the mask ROM download, and an open
//! loader). [`crate::usb`] is the real bus; tests use a fake.
//!
//! The rule this keeps: nothing is ever sent to a device in the mask ROM
//! except the download itself. Any rockusb command before the 0x471 area
//! leaves the ROM refusing the download.

use std::fmt;
use std::time::Duration;

use anyhow::{Result, bail};

use crate::board::Loader;
use crate::idblock::Area;
use crate::report::Report;

pub const ROCKCHIP_VID: u16 = 0x2207;
/// What the LeafKVM loader calls itself.
pub const LEAFKVM_LOADER_PRODUCT: &str = "LeafKVM in Loader Mode";
/// bcdDevice of the old U-Boot rockusb (the LeafKVM loader's is 0x0301).
pub const BCD_OLD_UBOOT: u16 = 0x0223;
/// bcdDevice of the RV1126B mask ROM.
pub const BCD_MASKROM: u16 = 0x0100;
/// The running system's USB gadget.
pub const GADGET_VID: u16 = 0x1D6B;
pub const GADGET_PID: u16 = 0x0104;

/// What a Rockchip device on the bus is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The mask ROM, waiting for a USB download.
    MaskRom,
    /// The LeafKVM bootloader in loader mode.
    Loader,
    /// The rockusb of the old (U-Boot era) firmware: not supported.
    OldLoader,
    /// Some other Rockchip device.
    Other,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::MaskRom => "mask ROM",
            Kind::Loader => "LeafKVM loader",
            Kind::OldLoader => "old U-Boot loader",
            Kind::Other => "unknown Rockchip device",
        })
    }
}

/// A device on the bus, never opened.
#[derive(Debug, Clone)]
pub struct Found {
    pub bus: String,
    pub address: u8,
    /// The physical port (`<bus>-<port>[.<port>...]`): unlike the address,
    /// it stays the same when the device re-enumerates.
    pub port: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub bcd_device: u16,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
    /// The driver bound to it (Windows only).
    pub driver: Option<String>,
    pub kind: Kind,
}

impl Found {
    /// Classify from the cached strings and bcdDevice. The mask ROM has no
    /// strings at all (lkdev's rule: iProduct is 0).
    pub fn classify(product: Option<&str>, manufacturer: Option<&str>, bcd_device: u16) -> Kind {
        match product {
            Some(LEAFKVM_LOADER_PRODUCT) => Kind::Loader,
            _ if manufacturer == Some("LeafKVM") => Kind::Loader,
            Some("USB download gadget") => Kind::OldLoader,
            _ if bcd_device == BCD_OLD_UBOOT => Kind::OldLoader,
            None if manufacturer.is_none() => Kind::MaskRom,
            // In case an OS reports a generic description for a device
            // without strings: never talk to what may be the mask ROM.
            _ if bcd_device == BCD_MASKROM => Kind::MaskRom,
            _ => Kind::Other,
        }
    }

    /// `bus:address`.
    pub fn location(&self) -> String {
        format!("{}:{}", self.bus, self.address)
    }

    /// Whether `-d <spec>` names this device: by port or by bus:address.
    pub fn matches(&self, spec: &str) -> bool {
        self.port == spec || self.location() == spec
    }

    pub fn describe(&self) -> String {
        let mut s = format!(
            "{:04x}:{:04x} bcdDevice {:04x} on port {} ({}, {})",
            self.vendor_id,
            self.product_id,
            self.bcd_device,
            self.port,
            self.location(),
            self.kind
        );
        if let Some(serial) = &self.serial {
            s += &format!(", serial {serial}");
        }
        s
    }
}

/// The running system's USB gadget, for the check after a flash.
#[derive(Debug, Clone)]
pub struct Gadget {
    pub location: String,
    pub serial: Option<String>,
}

/// The bus.
pub trait Bus {
    /// Rockchip devices on the bus, from cached descriptors only.
    fn scan(&self) -> Result<Vec<Found>>;
    /// LeafKVM Linux gadgets on the bus.
    fn gadgets(&self) -> Result<Vec<Gadget>>;
    /// Open a loader: claim it, run the Bulk-Only reset recovery.
    fn open_loader(&self, found: &Found) -> Result<Box<dyn Loader>>;
    /// Push `areas` to a device in the mask ROM, in order, waiting for the
    /// DDR init between the last 0x471 area and the 0x472 one. The device
    /// then re-enumerates as whatever the last area starts.
    fn maskrom_download(&self, found: &Found, areas: &[Area], report: &dyn Report) -> Result<()>;
    fn sleep(&self, duration: Duration);
}

/// How often the waits below look at the bus.
pub const POLL: Duration = Duration::from_millis(100);

/// The Rockchip devices that `-d` selects (all of them without it).
pub fn select(found: Vec<Found>, device: Option<&str>) -> Vec<Found> {
    match device {
        None => found,
        Some(spec) => found.into_iter().filter(|f| f.matches(spec)).collect(),
    }
}

/// The one Rockchip device on the bus (or at `-d`), if any. More than one
/// is an error: flashing must not guess.
pub fn find_one(bus: &dyn Bus, device: Option<&str>) -> Result<Option<Found>> {
    let found = select(bus.scan()?, device);
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.into_iter().next()),
        _ => bail!(
            "more than one Rockchip device on the bus; pick one with -d <port> or -d <bus>:<address>:\n  {}",
            found
                .iter()
                .map(Found::describe)
                .collect::<Vec<_>>()
                .join("\n  ")
        ),
    }
}

/// Wait up to `timeout` for the device at `port` (or the one device, if
/// None) to show up as `kind`. A match counts only once it is seen on two
/// looks in a row: a device mid-enumeration can be listed before its
/// strings are read.
pub fn wait_for(
    bus: &dyn Bus,
    port: Option<&str>,
    kind: Kind,
    timeout: Duration,
) -> Result<Option<Found>> {
    let polls = (timeout.as_millis() / POLL.as_millis()).max(1);
    let mut seen = false;
    for _ in 0..polls {
        match find_one(bus, port)? {
            Some(f) if f.kind == kind => {
                if seen {
                    return Ok(Some(f));
                }
                seen = true;
            }
            _ => seen = false,
        }
        bus.sleep(POLL);
    }
    Ok(None)
}

/// Wait up to `timeout` for the device on `port` to leave the bus (as it
/// does when it resets).
pub fn wait_gone(bus: &dyn Bus, port: &str, timeout: Duration) -> Result<bool> {
    let polls = (timeout.as_millis() / POLL.as_millis()).max(1);
    for _ in 0..polls {
        if !bus.scan()?.iter().any(|f| f.port == port) {
            return Ok(true);
        }
        bus.sleep(POLL);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify() {
        use Kind::*;
        assert_eq!(
            Found::classify(Some(LEAFKVM_LOADER_PRODUCT), Some("LeafKVM"), 0x0301),
            Loader
        );
        assert_eq!(Found::classify(None, Some("LeafKVM"), 0x0301), Loader);
        assert_eq!(Found::classify(None, None, 0x0100), MaskRom);
        assert_eq!(
            Found::classify(Some("USB download gadget"), Some("Rockchip"), 0x0223),
            OldLoader
        );
        assert_eq!(Found::classify(None, None, 0x0223), OldLoader);
        assert_eq!(Found::classify(Some("USB Device"), None, 0x0100), MaskRom);
        assert_eq!(
            Found::classify(Some("rk3588"), Some("Rockchip"), 0x0200),
            Other
        );
    }
}
