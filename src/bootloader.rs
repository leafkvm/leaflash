//! `leaflash bootloader`: put a bootloader on the SPI NOR, and nothing
//! else (internal: the bootloader image is not public).
//!
//! The same path as `install --idblock` without the firmware: the image is
//! checked, the board is put in the mask ROM and the image RAM-booted, the
//! env and the idblock are written to the NOR and read back (the config
//! region is erased only when the NOR was laid out differently), and the
//! board reboots. The SD card is never selected, read or written.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};

use crate::board::ResetTarget;
use crate::bus::Bus;
use crate::entry::{UartHost, Via};
use crate::install::{self, Expect, PostCheck};
use crate::nor;
use crate::report::Report;

#[derive(Debug, Clone)]
pub struct Options {
    pub device: Option<String>,
    pub idblock: PathBuf,
    pub maskrom_via: Via,
    pub post_check: PostCheck,
    pub no_reset: bool,
    pub yes: bool,
    pub dry_run: bool,
    pub wait: Duration,
}

/// What the command needs from the outside world.
pub struct Env<'a> {
    pub bus: &'a dyn Bus,
    pub uart: &'a mut dyn UartHost,
    /// Ask the user; true to go ahead.
    pub confirm: &'a mut dyn FnMut(&str) -> Result<bool>,
    pub report: &'a dyn Report,
}

pub fn run(opts: &Options, env: &mut Env) -> Result<()> {
    let report = env.report;
    let id = install::load_idblock(&opts.idblock, report)?;
    let mut loader = install::ram_boot_into_loader(
        env.bus,
        opts.device.as_deref(),
        env.uart,
        opts.maskrom_via,
        opts.wait,
        &id,
        report,
    )?;
    let loader = &mut *loader;
    let board = install::identify(loader, report)?;
    let probe = nor::probe(loader)?;
    report.stage(&probe.describe());

    let mut plan = String::from("About to:\n");
    plan += &install::nor_plan_line(&opts.idblock, &id, &probe);
    plan += if opts.no_reset {
        "  - leave the board in loader mode\n"
    } else {
        "  - reboot the board\n"
    };
    plan += "The SD card is not touched.\n";
    plan += "Keep the board powered and connected until leaflash is done.";
    report.stage(&plan);
    if opts.dry_run {
        report.stage(
            "Dry run: nothing was written. The board stays in loader mode, running the new \
             bootloader from RAM.",
        );
        return Ok(());
    }
    if !opts.yes && !(env.confirm)("Go ahead?")? {
        bail!("cancelled; nothing was written");
    }

    install::write_nor(loader, &probe, &id, report)?;
    if opts.no_reset {
        report.stage("Done; the board stays in loader mode (--no-reset).");
        return Ok(());
    }
    report.stage("Rebooting the board");
    loader.reset(ResetTarget::Normal)?;
    install::post_check(
        opts.post_check,
        env.bus,
        env.uart,
        report,
        &board,
        &Expect::AnySystem,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{STORAGE_SD0, STORAGE_SD1, STORAGE_SPI_NOR};
    use crate::fake::{FakeBus, FakeUartHost, Mode, Op, World};
    use crate::layout::{DEFAULT_ROOTFS_SIZE, SECTOR, Slot};
    use crate::report::Recorder;
    use std::cell::RefCell;

    /// A board with a flashed card (rootfs_a active) and a LeafKVM NOR whose
    /// config holds data.
    fn world(mode: Mode) -> World {
        let bus = FakeBus::new(World::new(Mode::Loader));
        {
            let found = bus.scan().unwrap().remove(0);
            let mut l = bus.open_loader(&found).unwrap();
            let r = Recorder::default();
            let layout = crate::sd::wipe(&mut *l, DEFAULT_ROOTFS_SIZE, &r).unwrap();
            let mut img = crate::fsinfo::tests::erofs_head("lks-0002-0038se");
            img.resize(200_000, 7);
            let path = std::env::temp_dir().join(format!("leaflash-bl-{}", fastrand::u32(..)));
            std::fs::write(&path, img).unwrap();
            crate::sd::write_image(&mut *l, layout.rootfs_a, &path, "rootfs_a", &r).unwrap();
            crate::sd::activate(&mut *l, Slot::A, &r).unwrap();
            std::fs::remove_file(path).ok();
        }
        let mut w = std::rc::Rc::try_unwrap(bus.world)
            .ok()
            .unwrap()
            .into_inner();
        w.nor[..65536].copy_from_slice(&crate::env::leafkvm());
        let config = (crate::layout::nor::CONFIG_LBA * SECTOR) as usize;
        w.nor[config..config + 8].copy_from_slice(b"littlefs");
        w.ops.clear();
        w.mode = mode;
        w
    }

    fn idblock_file() -> PathBuf {
        let path = std::env::temp_dir().join(format!("leaflash-idb-{}", fastrand::u32(..)));
        std::fs::write(&path, crate::idblock::tests::synthetic()).unwrap();
        path
    }

    fn opts(idblock: PathBuf, via: Via) -> Options {
        Options {
            device: None,
            idblock,
            maskrom_via: via,
            post_check: PostCheck::Auto,
            no_reset: false,
            yes: true,
            dry_run: false,
            wait: Duration::from_secs(5),
        }
    }

    fn run_with(
        world: World,
        opts: &Options,
        with_uart: bool,
        answer: bool,
    ) -> (FakeBus, Result<()>, Vec<String>) {
        let bus = FakeBus::new(world);
        let mut uart = FakeUartHost::new(bus.world.clone());
        let mut no_uart = crate::entry::NoUart;
        let answers = RefCell::new(answer);
        let mut confirm = |_q: &str| Ok(*answers.borrow());
        let report = Recorder::default();
        let result = {
            let uart: &mut dyn UartHost = if with_uart { &mut uart } else { &mut no_uart };
            let mut env = Env {
                bus: &bus,
                uart,
                confirm: &mut confirm,
                report: &report,
            };
            run(opts, &mut env)
        };
        let mut lines = report.lines.into_inner().unwrap();
        lines.extend(uart.commands.iter().map(|c| format!("uart: {c}")));
        (bus, result, lines)
    }

    /// Nothing selected, read, written or erased on the SD card.
    fn sd_untouched(w: &World) {
        for op in &w.ops {
            match op {
                Op::Switch(i) => assert_eq!(*i, STORAGE_SPI_NOR, "{op:?}"),
                Op::Read { medium, .. } | Op::Write { medium, .. } | Op::Erase { medium, .. } => {
                    assert!(
                        *medium != STORAGE_SD0 && *medium != STORAGE_SD1,
                        "SD access: {op:?}"
                    )
                }
                _ => {}
            }
        }
    }

    #[test]
    fn over_usb_from_loader_mode() {
        let before = world(Mode::Loader);
        let sd_before = before.sd.clone();
        let id = idblock_file();
        let (bus, result, lines) = run_with(before, &opts(id.clone(), Via::Usb), false, false);
        result.unwrap();
        let w = bus.world.borrow();
        sd_untouched(&w);
        assert_eq!(w.sd, sd_before);
        assert!(w.ops.contains(&Op::Reset(ResetTarget::MaskRom)));
        assert!(w.ops.iter().any(|op| matches!(op, Op::Download(0x472, _))));
        assert!(!w.maskrom_poisoned);
        // The NOR has the env and the idblock; the config was kept.
        assert_eq!(&w.nor[..65536], &crate::env::leafkvm()[..]);
        let data = crate::idblock::tests::synthetic();
        assert_eq!(&w.nor[65536..65536 + data.len()], &data[..]);
        let config = (crate::layout::nor::CONFIG_LBA * SECTOR) as usize;
        assert_eq!(&w.nor[config..config + 8], b"littlefs");
        assert_eq!(w.mode, Mode::Linux);
        assert!(lines.iter().any(|l| l.contains("SD card is not touched")));
        assert!(
            lines.iter().any(|l| l.contains("the board is up")),
            "{lines:?}"
        );
        std::fs::remove_file(id).ok();
    }

    #[test]
    fn over_the_uart_from_linux_with_a_console_check() {
        let mut w = world(Mode::Linux);
        // A NOR laid out by something else: its config gets erased.
        w.nor[..65536].fill(0xFF);
        let sd_before = w.sd.clone();
        let id = idblock_file();
        let (bus, result, lines) = run_with(w, &opts(id.clone(), Via::Uart), true, false);
        result.unwrap();
        let w = bus.world.borrow();
        sd_untouched(&w);
        assert_eq!(w.sd, sd_before);
        assert!(w.ops.contains(&Op::UartReset { maskrom: true }));
        let config = (crate::layout::nor::CONFIG_LBA * SECTOR) as usize;
        assert!(w.nor[config..].iter().all(|&b| b == 0xFF));
        assert!(
            lines.iter().any(|l| l.contains("running lks-0002-0038se")),
            "{lines:?}"
        );
        std::fs::remove_file(id).ok();
    }

    #[test]
    fn dry_run_and_declining_write_nothing() {
        let id = idblock_file();
        let mut o = opts(id.clone(), Via::Usb);
        o.dry_run = true;
        let (bus, result, _) = run_with(world(Mode::Loader), &o, false, false);
        result.unwrap();
        assert!(bus.world.borrow().changes().is_empty());
        assert_eq!(bus.world.borrow().mode, Mode::Loader);
        let mut o = opts(id.clone(), Via::Usb);
        o.yes = false;
        let (bus, result, _) = run_with(world(Mode::Loader), &o, false, false);
        assert!(format!("{:#}", result.unwrap_err()).contains("cancelled"));
        assert!(bus.world.borrow().changes().is_empty());
        std::fs::remove_file(id).ok();
    }

    #[test]
    fn no_reset_stays_in_loader_mode() {
        let id = idblock_file();
        let mut o = opts(id.clone(), Via::Usb);
        o.no_reset = true;
        let (bus, result, _) = run_with(world(Mode::Loader), &o, false, false);
        result.unwrap();
        let w = bus.world.borrow();
        assert_eq!(w.mode, Mode::Loader);
        assert!(!w.ops.contains(&Op::Reset(ResetTarget::Normal)));
        sd_untouched(&w);
        std::fs::remove_file(id).ok();
    }

    #[test]
    fn a_bad_image_is_refused_before_the_board_is_touched() {
        let path = std::env::temp_dir().join(format!("leaflash-badidb-{}", fastrand::u32(..)));
        let mut data = crate::idblock::tests::synthetic();
        data[600] ^= 1; // breaks component 0's SHA-256
        std::fs::write(&path, data).unwrap();
        let (bus, result, lines) = run_with(
            world(Mode::Linux),
            &opts(path.clone(), Via::Uart),
            true,
            true,
        );
        assert!(format!("{:#}", result.unwrap_err()).contains("SHA-256"));
        let w = bus.world.borrow();
        assert!(w.ops.is_empty());
        assert_eq!(w.mode, Mode::Linux);
        assert!(!lines.iter().any(|l| l.starts_with("uart:")));
        std::fs::remove_file(path).ok();
    }
}
