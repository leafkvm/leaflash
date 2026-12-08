//! The real bus: nusb for listing (cached descriptors only, nothing sent to
//! the devices), and rockusb's blocking nusb transport for the mask ROM
//! download and the loader commands.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use nusb::{DeviceInfo, MaybeFuture};
use rockusb::nusb_blocking::{self, Device, DeviceUnavailable};
use rockusb::operation::UsbOperationError;
use rockusb::protocol::CommandBlock;

use crate::board::{Capability, Loader, LoaderError, LoaderResult, ResetTarget, Vendor};
use crate::bus::{Bus, Found, GADGET_PID, GADGET_VID, Gadget, Kind, ROCKCHIP_VID};
use crate::idblock::{AREA_471, AREA_472, Area};
use crate::report::Report;

/// udev applies a new device's permissions a moment after it appears.
const PERMISSION_GRACE: Duration = Duration::from_secs(3);
/// The mask ROM wants the DDR init to finish before the next area.
const DDR_INIT_WAIT: Duration = Duration::from_secs(1);
const MASKROM_TIMEOUT: Duration = Duration::from_secs(10);

pub struct UsbBus;

/// The bus as people write it: "1", not usbfs's "001".
fn bus_of(info: &DeviceInfo) -> String {
    let id = info.bus_id();
    match id.parse::<u32>() {
        Ok(n) => n.to_string(),
        Err(_) => id.to_string(),
    }
}

fn port_of(info: &DeviceInfo) -> String {
    let chain: Vec<String> = info.port_chain().iter().map(u8::to_string).collect();
    if chain.is_empty() {
        format!("{}-?{}", bus_of(info), info.device_address())
    } else {
        format!("{}-{}", bus_of(info), chain.join("."))
    }
}

fn found_of(info: &DeviceInfo) -> Found {
    let product = info.product_string().map(str::to_owned);
    let manufacturer = info.manufacturer_string().map(str::to_owned);
    #[cfg(windows)]
    let driver = info.driver().map(str::to_owned);
    #[cfg(not(windows))]
    let driver = None;
    Found {
        bus: bus_of(info),
        address: info.device_address(),
        port: port_of(info),
        vendor_id: info.vendor_id(),
        product_id: info.product_id(),
        bcd_device: info.device_version(),
        kind: Found::classify(
            product.as_deref(),
            manufacturer.as_deref(),
            info.device_version(),
        ),
        manufacturer,
        product,
        serial: info.serial_number().map(str::to_owned),
        driver,
    }
}

impl UsbBus {
    fn lookup(&self, found: &Found) -> Result<DeviceInfo> {
        nusb::list_devices()
            .wait()
            .context("listing USB devices")?
            .find(|d| {
                d.vendor_id() == ROCKCHIP_VID
                    && bus_of(d) == found.bus
                    && d.device_address() == found.address
            })
            .ok_or_else(|| anyhow!("the device at {} has gone", found.location()))
    }

    /// Open and claim, retrying while udev has not granted access yet.
    fn open(&self, found: &Found) -> Result<Device> {
        let start = Instant::now();
        loop {
            let info = self.lookup(found)?;
            match Device::from_usb_device_info(&info) {
                Ok(device) => return Ok(device),
                Err(DeviceUnavailable::UsbError(e))
                    if e.kind() == nusb::ErrorKind::PermissionDenied
                        && start.elapsed() < PERMISSION_GRACE =>
                {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(open_error(found, e)),
            }
        }
    }
}

/// Explain the usual reasons a device cannot be opened.
fn open_error(found: &Found, e: DeviceUnavailable) -> anyhow::Error {
    let hint = match &e {
        DeviceUnavailable::UsbError(u) => match u.kind() {
            nusb::ErrorKind::PermissionDenied if cfg!(target_os = "linux") => {
                "\nhint: no permission for the USB device. Install leaflash's udev rules \
                 (`leaflash udev-rules | sudo tee /etc/udev/rules.d/70-leafkvm.rules`, then \
                 `sudo udevadm control --reload-rules && sudo udevadm trigger`) or run as root."
            }
            nusb::ErrorKind::Busy => "\nhint: another program has the device open.",
            nusb::ErrorKind::Unsupported | nusb::ErrorKind::NotFound if cfg!(windows) => {
                "\nhint: Windows has no WinUSB driver bound to the device. For a board in the \
                 mask ROM, install WinUSB for USB\\VID_2207&PID_110F with Zadig; if Rockchip's \
                 own driver (DriverAssistant) is installed, replace it with WinUSB the same way."
            }
            _ => "",
        },
        DeviceUnavailable::NotFound => "",
    };
    anyhow!("cannot open the device at {}: {e}{hint}", found.location())
}

impl Bus for UsbBus {
    fn scan(&self) -> Result<Vec<Found>> {
        Ok(nusb::list_devices()
            .wait()
            .context("listing USB devices")?
            .filter(|d| d.vendor_id() == ROCKCHIP_VID)
            .map(|d| found_of(&d))
            .collect())
    }

    fn gadgets(&self) -> Result<Vec<Gadget>> {
        Ok(nusb::list_devices()
            .wait()
            .context("listing USB devices")?
            .filter(|d| d.vendor_id() == GADGET_VID && d.product_id() == GADGET_PID)
            .map(|d| Gadget {
                location: port_of(&d),
                serial: d.serial_number().map(str::to_owned),
            })
            .collect())
    }

    fn open_loader(&self, found: &Found) -> Result<Box<dyn Loader>> {
        if found.kind != Kind::Loader {
            bail!("{} is not a LeafKVM loader", found.describe());
        }
        let mut device = self.open(found)?;
        // A host that went away mid-command leaves the loader waiting for
        // the rest of it.
        device.transport_mut().reset_recovery().with_context(|| {
            format!(
                "resetting the loader's USB transport ({})",
                found.location()
            )
        })?;
        Ok(Box::new(UsbLoader {
            device,
            found: found.clone(),
        }))
    }

    fn maskrom_download(&self, found: &Found, areas: &[Area], report: &dyn Report) -> Result<()> {
        if found.kind != Kind::MaskRom {
            bail!("{} is not in the mask ROM", found.describe());
        }
        // Opening reads cached descriptors and claims the interface: nothing
        // goes to the ROM before the first area.
        let mut device = self.open(found)?;
        device.transport_mut().set_timeout(MASKROM_TIMEOUT);
        let total: u64 = areas.iter().map(|a| a.data.len() as u64).sum();
        let mut bar = report.progress_begin(total, "mask ROM download");
        let debug = std::env::var_os("LEAFLASH_DEBUG").is_some();
        for (i, area) in areas.iter().enumerate() {
            let t = Instant::now();
            device
                .write_maskrom_area(area.area, area.data)
                .map_err(|e| anyhow!("mask ROM area {:#x} ({}): {e}", area.area, area.label))?;
            if debug {
                eprintln!(
                    "debug: area {:#x} {} ({} bytes): {:.3} s",
                    area.area,
                    area.label,
                    area.data.len(),
                    t.elapsed().as_secs_f64()
                );
            }
            bar.inc(area.data.len() as u64);
            let next = areas.get(i + 1).map(|a| a.area);
            if area.area == AREA_471 && next == Some(AREA_472) {
                std::thread::sleep(DDR_INIT_WAIT);
            }
        }
        bar.finish();
        Ok(())
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

struct UsbLoader {
    device: Device,
    found: Found,
}

type RockusbError = rockusb::device::Error<nusb_blocking::Error>;

fn loader_error(code: u8, e: RockusbError) -> LoaderError {
    use nusb::transfer::TransferError;
    match e {
        RockusbError::OperationError(UsbOperationError::FailedStatus) => {
            LoaderError::Rejected { code }
        }
        RockusbError::OperationError(other) => {
            LoaderError::Protocol(format!("command {code:#04x}: {other}"))
        }
        RockusbError::UsbError(nusb_blocking::Error::Timeout) => LoaderError::Timeout,
        RockusbError::UsbError(nusb_blocking::Error::Transfer(TransferError::Disconnected)) => {
            LoaderError::Disconnected
        }
        RockusbError::UsbError(other) => LoaderError::Usb(format!("command {code:#04x}: {other}")),
    }
}

fn lba32(lba: u64) -> LoaderResult<u32> {
    u32::try_from(lba).map_err(|_| LoaderError::Protocol(format!("sector {lba} is out of range")))
}

impl Loader for UsbLoader {
    fn describe(&self) -> String {
        self.found.describe()
    }

    fn serial(&self) -> Option<String> {
        self.found.serial.clone()
    }

    fn capability(&mut self) -> LoaderResult<Capability> {
        let cap = self
            .device
            .capability()
            .map_err(|e| loader_error(0xAA, e))?;
        Ok(Capability(cap.inner().try_into().unwrap()))
    }

    fn switch_storage(&mut self, index: u8) -> LoaderResult<()> {
        self.device
            .custom(CommandBlock::custom(0x2A).with_opcode(index))
            .map_err(|e| loader_error(0x2A, e))
    }

    fn storage(&mut self) -> LoaderResult<u8> {
        let mut reply = [0u8; 4];
        self.device
            .custom_read(CommandBlock::custom(0x2B), &mut reply)
            .map_err(|e| loader_error(0x2B, e))?;
        let mask = u32::from_le_bytes(reply);
        if mask.count_ones() != 1 {
            return Err(LoaderError::Protocol(format!(
                "storage reply {mask:#x} is not one-hot"
            )));
        }
        Ok(mask.trailing_zeros() as u8)
    }

    fn sectors(&mut self) -> LoaderResult<u64> {
        let info = self
            .device
            .flash_info()
            .map_err(|e| loader_error(0x1A, e))?;
        Ok(u64::from(info.sectors()))
    }

    fn read(&mut self, lba: u64, buf: &mut [u8]) -> LoaderResult<()> {
        let got = self
            .device
            .read_lba(lba32(lba)?, buf)
            .map_err(|e| loader_error(0x14, e))?;
        if got as usize != buf.len() {
            return Err(LoaderError::Protocol(format!(
                "short read at sector {lba}: {got} of {} bytes",
                buf.len()
            )));
        }
        Ok(())
    }

    fn write(&mut self, lba: u64, data: &[u8]) -> LoaderResult<()> {
        let put = self
            .device
            .write_lba(lba32(lba)?, data)
            .map_err(|e| loader_error(0x15, e))?;
        if put as usize != data.len() {
            return Err(LoaderError::Protocol(format!(
                "short write at sector {lba}: {put} of {} bytes",
                data.len()
            )));
        }
        Ok(())
    }

    fn erase(&mut self, lba: u64, count: u64) -> LoaderResult<()> {
        let count = u16::try_from(count)
            .map_err(|_| LoaderError::Protocol(format!("erase of {count} sectors at once")))?;
        self.device
            .erase_lba(lba32(lba)?, count)
            .map_err(|e| loader_error(0x25, e))
    }

    fn vendor_in(&mut self, cmd: Vendor, opcode: u8, buf: &mut [u8]) -> LoaderResult<()> {
        let code = checked_code(cmd)?;
        self.device
            .custom_read(CommandBlock::custom(code).with_opcode(opcode), buf)
            .map_err(|e| loader_error(code, e))?;
        Ok(())
    }

    fn vendor_out(&mut self, cmd: Vendor, opcode: u8, data: &[u8]) -> LoaderResult<()> {
        let code = checked_code(cmd)?;
        self.device
            .custom_write(CommandBlock::custom(code).with_opcode(opcode), data)
            .map_err(|e| loader_error(code, e))?;
        Ok(())
    }

    fn reset(&mut self, target: ResetTarget) -> LoaderResult<()> {
        match self
            .device
            .custom(CommandBlock::custom(0xFF).with_opcode(target.subcode()))
        {
            Ok(()) => Ok(()),
            // Some loaders drop off the bus before the status block.
            Err(e) => match loader_error(0xFF, e) {
                e if e.is_gone() => Ok(()),
                e => Err(e),
            },
        }
    }

    fn set_timeout(&mut self, timeout: Duration) {
        self.device.transport_mut().set_timeout(timeout);
    }
}

/// Belt and braces: whatever [`Vendor`] grows, never send an OTP burn.
fn checked_code(cmd: Vendor) -> LoaderResult<u8> {
    let code = cmd.code();
    if (0xC3..=0xC5).contains(&code) {
        return Err(LoaderError::Protocol(format!(
            "refusing to send OTP-burning command {code:#04x}"
        )));
    }
    Ok(code)
}
