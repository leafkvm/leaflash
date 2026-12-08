//! Getting the board into the mode a command needs: loader mode for every
//! flash, the mask ROM for a RAM boot of a bootloader image.
//!
//! The ways in, in the order they are tried:
//! - into loader mode: it is already there; the board's Linux console
//!   (`reboot loader`, with `--uart`); otherwise the user is asked to do it
//!   (web UI, LCD menu, or BOOT held at power-on) and leaflash waits;
//! - into the mask ROM: it is already there; a loader on the bus is reset
//!   into it over USB; the UART's reset lines; the console (`devmem` on the
//!   boot-mode register and a CRU reset, for boards whose reset lines do
//!   nothing); otherwise the user is asked.
//!
//! A device in the mask ROM is never sent anything but the download.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::board::{Loader, ResetTarget};
use crate::bus::{self, Bus, Found, Kind};
use crate::idblock::Idblock;
use crate::report::Report;
use crate::uart;

/// The mask ROM shows up this long after a reset into it.
pub const MASKROM_TIMEOUT: Duration = Duration::from_secs(15);
/// The loader shows up this long after a RAM boot or a `reboot loader`.
pub const LOADER_TIMEOUT: Duration = Duration::from_secs(40);

/// The board's debug UART, as the flows use it.
pub trait UartHost {
    /// The port, if there is one to use.
    fn port(&self) -> Option<PathBuf>;
    /// Reset through the DTR/RTS lines.
    fn reset(&mut self, maskrom: bool) -> Result<()>;
    /// Log in on the console and run `cmd`; returns its output and status.
    fn run(&mut self, cmd: &str, timeout: Duration) -> Result<(String, i32)>;
    /// Log in on the console and send `cmd` without waiting for it (it reboots).
    fn fire(&mut self, cmd: &str) -> Result<()>;
}

/// No UART.
pub struct NoUart;

impl UartHost for NoUart {
    fn port(&self) -> Option<PathBuf> {
        None
    }
    fn reset(&mut self, _maskrom: bool) -> Result<()> {
        bail!("no UART (name the board's debug UART with --uart)")
    }
    fn run(&mut self, _cmd: &str, _timeout: Duration) -> Result<(String, i32)> {
        bail!("no UART (name the board's debug UART with --uart)")
    }
    fn fire(&mut self, _cmd: &str) -> Result<()> {
        bail!("no UART (name the board's debug UART with --uart)")
    }
}

/// The real debug UART at `path`, opened only for each use.
pub struct RealUart {
    pub path: PathBuf,
}

impl RealUart {
    /// `--uart` as given: a port name, or "auto" for the one CH340 found.
    pub fn from_arg(arg: Option<&str>) -> Result<Option<RealUart>> {
        match arg {
            None => Ok(None),
            Some("auto") => Ok(Some(RealUart {
                path: uart::pick_port(None)?,
            })),
            Some(p) => Ok(Some(RealUart {
                path: uart::pick_port(Some(p))?,
            })),
        }
    }

    fn console(&self) -> Result<uart::Console> {
        let mut console = uart::Console::new(uart::Port::open(&self.path)?);
        console.login(Duration::from_secs(90)).with_context(|| {
            format!(
                "logging in on {} (is the board running its system? In loader mode or the \
                 mask ROM there is no shell on the console)",
                self.path.display()
            )
        })?;
        Ok(console)
    }
}

impl UartHost for RealUart {
    fn port(&self) -> Option<PathBuf> {
        Some(self.path.clone())
    }

    fn reset(&mut self, maskrom: bool) -> Result<()> {
        let mut port = uart::Port::open(&self.path)?;
        uart::ResetLines::reset(&mut port, maskrom)
    }

    fn run(&mut self, cmd: &str, timeout: Duration) -> Result<(String, i32)> {
        let mut console = self.console()?;
        let out = console.run(cmd, timeout)?;
        // Leave the console as a person would find it.
        let _ = console.run("stty echo", Duration::from_secs(5));
        let _ = console.fire("exit");
        Ok(out)
    }

    fn fire(&mut self, cmd: &str) -> Result<()> {
        let mut console = self.console()?;
        console.fire(cmd)
    }
}

/// How to get into the mask ROM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Via {
    /// Whatever works: USB from a loader, then the UART lines, then the console.
    Auto,
    /// RockUSB reset of a running loader.
    Usb,
    /// The UART's DTR/RTS reset lines.
    Uart,
    /// The board's Linux console (`devmem` on the boot-mode register).
    Console,
}

/// The `-d` filter to keep using after the device re-enumerates: a port
/// stays the same, an address does not (and on WSL even the port can
/// change, so without `-d` the one Rockchip device is followed).
pub fn track(device: Option<&str>) -> Option<&str> {
    device.filter(|d| !d.contains(':'))
}

fn explain_loader_entry(report: &dyn Report) {
    report.stage(
        "Put the board in loader mode: in the web UI (Settings > Advanced > Loader mode), \
         from the LCD menu, or by holding the BOOT button while powering on and choosing \
         Boot > Loader mode. Connect its USB-C port to this computer.",
    );
    if crate::platform::is_wsl() {
        report.stage(&crate::platform::wsl_hint());
    }
}

fn refuse(found: &Found) -> Result<()> {
    match found.kind {
        Kind::Loader => Ok(()),
        Kind::MaskRom => bail!(
            "the board is in the mask ROM ({}): it has no working bootloader on its NOR. \
             leaflash can only restore one from a bootloader image (an internal tool); \
             please contact LeafKVM support.",
            found.describe()
        ),
        Kind::OldLoader => bail!(
            "this board runs the old (U-Boot era) firmware and loader ({}), which leaflash \
             does not support; please contact LeafKVM support to update it.",
            found.describe()
        ),
        Kind::Other => bail!("{} is not a LeafKVM board", found.describe()),
    }
}

/// Open the board's loader, getting it into loader mode first if needed.
pub fn reach_loader(
    bus: &dyn Bus,
    device: Option<&str>,
    uart: &mut dyn UartHost,
    wait: Duration,
    report: &dyn Report,
) -> Result<Box<dyn Loader>> {
    if let Some(found) = bus::find_one(bus, device)? {
        refuse(&found)?;
        return bus.open_loader(&found);
    }
    if uart.port().is_some() {
        report.stage("No board in loader mode; asking its Linux console to reboot into it.");
        uart.fire("reboot loader")
            .context("asking the board's console for loader mode")?;
    } else {
        if !bus.gadgets()?.is_empty() {
            report.stage("The board is running its system, not in loader mode.");
        } else {
            report.stage("No LeafKVM board found on USB.");
        }
        explain_loader_entry(report);
        if wait.is_zero() {
            bail!("no board in loader mode");
        }
        report.stage(&format!("Waiting up to {} s for it...", wait.as_secs()));
    }
    let wait = if uart.port().is_some() {
        LOADER_TIMEOUT.max(wait)
    } else {
        wait
    };
    match bus::wait_for(bus, track(device), Kind::Loader, wait)? {
        Some(found) => {
            report.stage(&format!("Found {}", found.describe()));
            bus.open_loader(&found)
        }
        None => {
            if let Some(found) = bus::find_one(bus, device)? {
                refuse(&found)?;
            }
            bail!(
                "no board in loader mode appeared within {} s",
                wait.as_secs()
            )
        }
    }
}

/// Get the board into the mask ROM; returns it as found there.
pub fn reach_maskrom(
    bus: &dyn Bus,
    device: Option<&str>,
    uart: &mut dyn UartHost,
    via: Via,
    wait: Duration,
    report: &dyn Report,
) -> Result<Found> {
    let found = bus::find_one(bus, device)?;
    let port = track(device);
    match (&found, via) {
        (Some(f), Via::Auto) if f.kind == Kind::MaskRom => return Ok(f.clone()),
        (Some(f), Via::Auto | Via::Usb) if f.kind == Kind::Loader => {
            report.stage("Resetting the loader into the mask ROM over USB");
            bus.open_loader(f)?.reset(ResetTarget::MaskRom)?;
            bus::wait_gone(bus, &f.port, Duration::from_secs(5))?;
            return bus::wait_for(bus, port, Kind::MaskRom, MASKROM_TIMEOUT)?.ok_or_else(|| {
                anyhow::anyhow!("the board did not come back in the mask ROM after the USB reset")
            });
        }
        (Some(f), Via::Usb) => bail!(
            "--maskrom-via usb needs a board in loader mode, not {}",
            f.describe()
        ),
        (None, Via::Usb) => bail!("--maskrom-via usb needs a board in loader mode on USB"),
        (Some(f), _) if f.kind == Kind::OldLoader => {
            bail!("{}: the old U-Boot loader is not supported", f.describe())
        }
        _ => {}
    }
    if uart.port().is_some() && matches!(via, Via::Auto | Via::Uart) {
        report.stage("Resetting the board into the mask ROM with the UART's reset lines");
        uart.reset(true)?;
        if let Some(f) = bus::wait_for(bus, port, Kind::MaskRom, MASKROM_TIMEOUT)? {
            return Ok(f);
        }
        if via == Via::Uart {
            bail!("the board did not show up in the mask ROM after the UART reset");
        }
        report.stage("The UART reset did not bring up the mask ROM; trying the console.");
        // The reset (even one that did not take) may have rebooted it.
    }
    if uart.port().is_some() && matches!(via, Via::Auto | Via::Console) {
        report.stage("Asking the board's Linux console to reset into the mask ROM");
        uart.fire(uart::MASKROM_DEVMEM)?;
        return bus::wait_for(bus, port, Kind::MaskRom, MASKROM_TIMEOUT)?.ok_or_else(|| {
            anyhow::anyhow!("the board did not show up in the mask ROM after the console reset")
        });
    }
    if via != Via::Auto {
        bail!("--maskrom-via {via:?} needs the board's debug UART (--uart)");
    }
    report.stage(
        "Put the board in the mask ROM (loader mode, so leaflash can reset it over USB, or \
         connect its debug UART and pass --uart).",
    );
    if wait.is_zero() {
        bail!("no board in the mask ROM or in loader mode");
    }
    report.stage(&format!("Waiting up to {} s...", wait.as_secs()));
    let polls = (wait.as_millis() / bus::POLL.as_millis()).max(1);
    for _ in 0..polls {
        if let Some(f) = bus::find_one(bus, device)?
            && (f.kind == Kind::MaskRom || f.kind == Kind::Loader)
        {
            return reach_maskrom(bus, device, uart, Via::Auto, Duration::ZERO, report);
        }
        bus.sleep(bus::POLL);
    }
    bail!("no board appeared within {} s", wait.as_secs())
}

/// RAM-boot `idblock` on a board in the mask ROM and open the loader it
/// starts.
pub fn ram_boot(
    bus: &dyn Bus,
    device: Option<&str>,
    found: &Found,
    idblock: &Idblock,
    report: &dyn Report,
) -> Result<Box<dyn Loader>> {
    let areas = idblock.maskrom_areas()?;
    report.stage(&format!(
        "Loading the bootloader into RAM through the mask ROM ({})",
        found.describe()
    ));
    // Let enumeration settle: the download is the first thing the ROM hears.
    bus.sleep(Duration::from_millis(200));
    bus.maskrom_download(found, &areas, report)?;
    bus::wait_gone(bus, &found.port, Duration::from_secs(5))?;
    let loader =
        bus::wait_for(bus, track(device), Kind::Loader, LOADER_TIMEOUT)?.ok_or_else(|| {
            anyhow::anyhow!(
                "the bootloader did not come up in loader mode within {} s of the download",
                LOADER_TIMEOUT.as_secs()
            )
        })?;
    report.stage(&format!("Loader up: {}", loader.describe()));
    bus.open_loader(&loader)
}
