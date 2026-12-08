//! `leaflash info`: what is on the bus and, for a board in loader mode,
//! what it says about itself and what is on its storage. Read-only, and a
//! device in the mask ROM is listed but never talked to.

use anyhow::{Context, Result};

use crate::board::{Loader, Vendor};
use crate::bus::{self, Bus, Kind};
use crate::media;
use crate::nor;
use crate::otp::{self, ProvisionState};
use crate::report::Report;
use crate::sd;
use crate::uart;

pub fn run(bus: &dyn Bus, device: Option<&str>, report: &dyn Report) -> Result<()> {
    let found = bus::select(bus.scan()?, device);
    if found.is_empty() {
        report.stage("No Rockchip device on USB.");
    }
    for f in &found {
        let mut line = format!("USB: {}", f.describe());
        match (&f.manufacturer, &f.product) {
            (Some(m), Some(p)) => line += &format!(", {m:?} {p:?}"),
            (None, Some(p)) => line += &format!(", {p:?}"),
            _ => {}
        }
        if let Some(d) = &f.driver {
            line += &format!(", driver {d}");
        }
        report.stage(&line);
    }
    for g in bus.gadgets()? {
        report.stage(&format!(
            "USB: LeafKVM system running (gadget on port {}, serial {})",
            g.location,
            g.serial.as_deref().unwrap_or("?")
        ));
    }
    let ports = uart::find_ports();
    if !ports.is_empty() {
        report.stage(&format!(
            "Serial: CH340 ports {}",
            ports
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if crate::platform::is_wsl() && found.is_empty() {
        report.stage(&crate::platform::wsl_hint());
    }

    let [f] = &found[..] else {
        return Ok(());
    };
    match f.kind {
        Kind::MaskRom => {
            report.stage(
                "The board is in the mask ROM. It is not queried: anything sent to it before \
                 a download makes it refuse the download.",
            );
            Ok(())
        }
        Kind::OldLoader => {
            report.stage("This is the old U-Boot loader; leaflash does not support it.");
            Ok(())
        }
        Kind::Other => Ok(()),
        Kind::Loader => {
            let mut loader = bus.open_loader(f)?;
            describe_loader(&mut *loader, report)
        }
    }
}

fn describe_loader(loader: &mut dyn Loader, report: &dyn Report) -> Result<()> {
    let cap = loader.capability().context("reading the capabilities")?;
    report.stage(&format!("Loader capabilities: {cap}"));
    if let Some(serial) = loader.serial() {
        report.stage(&format!(
            "Serial {serial}, device id {}",
            otp::device_id(&serial)
        ));
    }
    if cap.read_otp() {
        let mut reply = [0u8; 17];
        if loader.vendor_in(Vendor::ReadOtp, 0, &mut reply).is_ok() && reply[0] != 0 {
            let uuid: [u8; 16] = reply[1..].try_into().unwrap();
            let derived = otp::serial_from_uuid(&uuid);
            let agrees = loader.serial().is_some_and(|s| s == derived);
            report.stage(&format!(
                "SoC id {} (serial {derived}{})",
                hex::encode(uuid),
                if agrees {
                    ", matches USB"
                } else {
                    ", DOES NOT match USB"
                }
            ));
        }
    }
    if cap.provision_state() {
        let mut reply = [0u8; 16];
        loader
            .vendor_in(Vendor::ProvisionState, 0, &mut reply)
            .context("reading the OTP state")?;
        let p = ProvisionState::parse(&reply);
        report.stage(&format!(
            "OTP: hardware {}, device key {}, protection marker {}{}",
            match p.hw_version() {
                Some(h) => format!("{h} (firmware label board {})", h.label_board()),
                None => format!("unknown (word {})", hex::encode(p.word)),
            },
            p.key,
            match p.marker {
                Some(true) => "valid",
                Some(false) => "missing",
                None => "unreadable",
            },
            if p.provisioned() {
                "; provisioned"
            } else {
                "; NOT provisioned"
            }
        ));
    }
    if !cap.missing_for_flashing().is_empty() {
        report.stage("This loader cannot be flashed through; storage is not read.");
        return Ok(());
    }
    match nor::probe(loader) {
        Ok(n) => report.stage(&n.describe()),
        Err(e) => report.stage(&format!("SPI NOR: {e:#}")),
    }
    match sd::probe(loader) {
        Ok(s) => report.stage(&s.describe()),
        Err(e) => report.stage(&format!("SD card: {e:#}")),
    }
    let _ = media::select(loader, crate::board::Medium::Nor);
    Ok(())
}
