//! Device selection for the developer commands (`flash`, `switch-rootfs`,
//! the TUI): the board must already be in loader mode.

use anyhow::{Result, bail};

use crate::board::{Loader, Medium};
use crate::bus::{self, Bus, Kind};
use crate::flash::LayoutInfo;
use crate::layout::SECTOR;
use crate::sd;
use crate::usb::UsbBus;

/// A Rockchip device on the bus, for pickers.
#[derive(Debug, Clone)]
pub struct DeviceSummary {
    /// What `-d` takes: the device's port.
    pub spec: String,
    pub kind: Kind,
    pub label: String,
}

impl DeviceSummary {
    pub fn available(&self) -> bool {
        self.kind == Kind::Loader
    }
}

pub fn list() -> Result<Vec<DeviceSummary>> {
    Ok(UsbBus
        .scan()?
        .into_iter()
        .map(|f| DeviceSummary {
            spec: f.port.clone(),
            kind: f.kind,
            label: f.describe(),
        })
        .collect())
}

/// Open the one board in loader mode (or the one `spec` names).
pub fn open(spec: Option<&str>) -> Result<Box<dyn Loader>> {
    let bus = UsbBus;
    match bus::find_one(&bus, spec)? {
        None => bail!(
            "no Rockchip device found{}; put the board in loader mode",
            spec.map(|s| format!(" at {s}")).unwrap_or_default()
        ),
        Some(f) if f.kind == Kind::Loader => bus.open_loader(&f),
        Some(f) => bail!(
            "{} is not a LeafKVM loader; these commands need the board in loader mode",
            f.describe()
        ),
    }
}

#[derive(Debug, Clone)]
pub struct SdProbe {
    pub total_bytes: u64,
    pub total_sectors: u64,
    pub existing: Option<LayoutInfo>,
}

/// The SD card of the board at `spec`: its size and LeafKVM layout.
pub fn probe_sd(spec: &str) -> Result<SdProbe> {
    let mut loader = open(Some(spec))?;
    let loader = &mut *loader;
    crate::media::require_capabilities(loader)?;
    let p = sd::probe(loader)?;
    let _ = crate::media::select(loader, Medium::Sd);
    Ok(SdProbe {
        total_bytes: p.sectors * SECTOR,
        total_sectors: p.sectors,
        existing: p.table.as_ref().ok().and_then(LayoutInfo::of),
    })
}
