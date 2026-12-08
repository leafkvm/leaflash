//! `leaflash install`: put firmware on a board.
//!
//! The user's path, and the default: the board in loader mode; its OTP
//! state says it is provisioned; the prod server says which firmware it gets
//! (stable channel, EROFS, the variant the server picks) and, through the
//! board's own challenge answer, where to download it; the image is
//! checked (BLAKE3, label, board); it goes into the slot that is not
//! booting, is read back, and only then becomes the active slot; the board
//! reboots and leaflash checks it came up. The partition table and
//! userdata are not touched: the same as an OTA update.
//!
//! `--wipe` re-partitions the card instead (factory reset). Internal
//! options: `--idblock` puts a bootloader on the NOR first (RAM-booting it
//! from the mask ROM), `--rootfs` installs a local image.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::board::{Loader, ResetTarget, Vendor};
use crate::bus::{self, Bus};
use crate::entry::{self, UartHost, Via};
use crate::fsinfo::{self, FirmwareLabel, FsInfo};
use crate::idblock::Idblock;
use crate::layout::{self, Active, Layout, Size, Slot, Span};
use crate::media;
use crate::nor::{self, NorProbe};
use crate::otp::{self, HwVersion, ProvisionState};
use crate::prod::{self, ProdApi, Want};
use crate::report::Report;
use crate::sd::{self, SdProbe};

/// How to check the board came up after the flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PostCheck {
    /// The console if there is a UART, else the USB gadget.
    Auto,
    /// Wait for the running system's USB gadget with the board's serial.
    Usb,
    /// Log in on the console and read the running firmware's label.
    Uart,
    None,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub device: Option<String>,
    pub idblock: Option<PathBuf>,
    pub rootfs: Option<PathBuf>,
    pub wipe: bool,
    pub rootfs_size: u64,
    pub channel: String,
    pub version: Option<i64>,
    pub maskrom_via: Via,
    pub post_check: PostCheck,
    pub no_reset: bool,
    pub yes: bool,
    pub dry_run: bool,
    pub force: bool,
    pub wait: Duration,
}

/// Downloads `url` (BLAKE3 `hash`, type `typ`) into the cache.
pub type Fetch = dyn Fn(&str, &str, &str, &dyn Report) -> Result<PathBuf>;

/// What `install` needs from the outside world.
pub struct Env<'a> {
    pub bus: &'a dyn Bus,
    pub prod: &'a dyn ProdApi,
    pub uart: &'a mut dyn UartHost,
    pub fetch: &'a Fetch,
    /// Ask the user `question`; true to go ahead.
    pub confirm: &'a mut dyn FnMut(&str) -> Result<bool>,
    pub report: &'a dyn Report,
}

/// The image to install, checked.
#[derive(Debug, Clone)]
pub struct Image {
    pub path: PathBuf,
    pub size: u64,
    pub fs: Option<FsInfo>,
    pub label: Option<FirmwareLabel>,
    /// Where it came from, for the plan.
    pub origin: String,
}

impl Image {
    pub fn inspect(path: &Path, origin: String) -> Result<Image> {
        let size = std::fs::metadata(path)
            .with_context(|| format!("reading {}", path.display()))?
            .len();
        let mut head = vec![0u8; fsinfo::HEAD_LEN];
        let n = std::io::Read::read(
            &mut std::fs::File::open(path)
                .with_context(|| format!("opening {}", path.display()))?,
            &mut head,
        )?;
        let fs = if n == head.len() {
            fsinfo::inspect(&head)
        } else {
            None
        };
        let label = fs.as_ref().and_then(|f| FirmwareLabel::parse(&f.label));
        Ok(Image {
            path: path.to_path_buf(),
            size,
            fs,
            label,
            origin,
        })
    }
}

/// Check an image is LeafKVM firmware for this board (and the release
/// asked for). Problems are errors, or warnings with `force`.
pub fn check_image(
    image: &Image,
    hw: Option<HwVersion>,
    version: Option<i64>,
    variant: Option<&str>,
    force: bool,
    report: &dyn Report,
) -> Result<()> {
    let mut problems = Vec::new();
    match (&image.fs, &image.label) {
        (None, _) => problems.push(format!(
            "{} is neither an EROFS nor an ext2/3/4 image",
            image.path.display()
        )),
        (Some(fs), None) => problems.push(format!(
            "its label {:?} is not a LeafKVM firmware label (lks-XXXX-YYYYvv)",
            fs.label
        )),
        (Some(_), Some(label)) => {
            match hw {
                Some(hw) if (hw.product, hw.major) != (label.product, label.major) => problems
                    .push(format!(
                        "it is firmware for board {:02x}{:02x}, and this board is {} (label {})",
                        label.product,
                        label.major,
                        hw.label_board(),
                        hw
                    )),
                Some(_) => {}
                None => report.stage(
                    "warning: the board's hardware version is unknown (no OTP word); \
                     the image's board cannot be checked",
                ),
            }
            if let Some(v) = version
                && i64::from(label.version) != v
            {
                problems.push(format!(
                    "it is version {}, not the {v} asked for",
                    label.version
                ));
            }
            if let Some(var) = variant
                && label.variant != var
            {
                problems.push(format!("it is variant {}, not {var}", label.variant));
            }
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    let text = problems.join("; ");
    if force {
        report.stage(&format!("warning (--force): {text}"));
        Ok(())
    } else {
        bail!("refusing the image: {text} (--force overrides)")
    }
}

/// What will be done to the SD card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdPlan {
    /// The new layout when the card is wiped.
    pub wipe: Option<Layout>,
    pub target: Slot,
    pub span: Span,
    /// The slot booting now.
    pub previous: Option<Slot>,
}

/// Decide where the image goes.
pub fn plan_sd(probe: &SdProbe, wipe: bool, rootfs_size: u64, image_size: u64) -> Result<SdPlan> {
    let plan = if wipe {
        let layout = Layout::standard(probe.sectors, rootfs_size)?;
        SdPlan {
            wipe: Some(layout),
            target: Slot::A,
            span: layout.rootfs_a,
            previous: probe.table.as_ref().ok().and_then(|t| t.active_slot()),
        }
    } else {
        let table = probe.table.as_ref().map_err(|e| {
            anyhow!("the SD card has no readable partition table ({e}); use --wipe to set it up")
        })?;
        let layout = table.layout.ok_or_else(|| {
            anyhow!("the SD card is not laid out for LeafKVM (rootfs_a, rootfs_b, userdata); use --wipe to set it up")
        })?;
        if !table.slots_match() {
            bail!("rootfs_a and rootfs_b differ in size; use --wipe to set the card up again");
        }
        let (target, previous) = match &table.active {
            Active::Slot(s) => (s.other(), Some(*s)),
            Active::None => (Slot::A, None),
            Active::Other(name) => {
                bail!("the card boots {name}, not a rootfs slot; use --wipe to set it up again")
            }
        };
        SdPlan {
            wipe: None,
            target,
            span: layout.slot(target),
            previous,
        }
    };
    if image_size > plan.span.bytes() {
        bail!(
            "the image ({}) does not fit in {} ({}){}",
            Size(image_size),
            plan.target,
            Size(plan.span.bytes()),
            if wipe {
                "; pass a larger --rootfs-size"
            } else {
                ""
            }
        );
    }
    Ok(plan)
}

/// What the board told us about itself.
pub(crate) struct Board {
    serial: String,
    device_id: String,
    provision: Option<ProvisionState>,
    /// Whether the loader can answer the server's challenge.
    oem_cipher: bool,
}

pub(crate) fn identify(loader: &mut dyn Loader, report: &dyn Report) -> Result<Board> {
    let cap = media::require_capabilities(loader)?;
    let serial = loader
        .serial()
        .filter(|s| otp::is_serial(s))
        .ok_or_else(|| anyhow!("the loader has no LeafKVM serial number"))?;
    let provision = if cap.provision_state() {
        let mut reply = [0u8; 16];
        loader
            .vendor_in(Vendor::ProvisionState, 0, &mut reply)
            .context("reading the OTP state")?;
        Some(ProvisionState::parse(&reply))
    } else {
        None
    };
    let device_id = otp::device_id(&serial);
    report.stage(&format!("Loader: {}", loader.describe()));
    report.stage(&format!(
        "Board: serial {serial}, hardware {}, device key {}",
        provision
            .and_then(|p| p.hw_version())
            .map(|h| h.to_string())
            .unwrap_or_else(|| "unknown".into()),
        provision
            .map(|p| p.key.to_string())
            .unwrap_or_else(|| "unknown (old loader)".into())
    ));
    Ok(Board {
        serial,
        device_id,
        provision,
        oem_cipher: cap.oem_cipher(),
    })
}

/// The firmware the prod server has for this board, downloaded and checked.
fn server_image(
    opts: &Options,
    env: &Env,
    loader: &mut dyn Loader,
    board: &Board,
) -> Result<Image> {
    let provision = board.provision.ok_or_else(|| {
        anyhow!("this loader cannot report the OTP state; its bootloader is too old")
    })?;
    if !board.oem_cipher {
        bail!(
            "this loader cannot answer the firmware server's challenge; its bootloader is too old"
        );
    }
    if !provision.provisioned() {
        bail!(
            "this board is not provisioned (hardware word {}, device key {}): the firmware \
             server cannot authenticate it. Please contact LeafKVM support.",
            hex::encode(provision.word),
            provision.key
        );
    }
    let want = match opts.version {
        Some(v) => Want::Version(v),
        None => Want::Channel(opts.channel.clone()),
    };
    let release = prod::find_release(env.prod, &board.device_id, &want, prod::DEFAULT_TYPE)?;
    env.report.stage(&format!(
        "Firmware: version {} ({}){}",
        release.version,
        release.id,
        if release.channels.is_empty() {
            String::new()
        } else {
            format!(", channels {}", release.channels.join(", "))
        }
    ));
    let url = prod::download_url(env.prod, loader, &board.device_id, &release)?;
    let variant = prod::variant_of_url(&url.url);
    let path = (env.fetch)(&url.url, &url.hash, prod::DEFAULT_TYPE, env.report)?;
    let image = Image::inspect(
        &path,
        format!(
            "firmware {} from the LeafKVM server ({})",
            release.version, release.id
        ),
    )?;
    check_image(
        &image,
        provision.hw_version(),
        Some(release.version),
        variant.as_deref(),
        opts.force,
        env.report,
    )?;
    Ok(image)
}

/// Read and check a bootloader image, before the board is touched.
pub(crate) fn load_idblock(path: &Path, report: &dyn Report) -> Result<Idblock> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let id = Idblock::parse(data).with_context(|| format!("{}", path.display()))?;
    id.maskrom_areas()
        .with_context(|| format!("{}", path.display()))?;
    report.stage(&format!("Bootloader image: {}", id.describe()));
    Ok(id)
}

/// Get the board into the mask ROM and RAM-boot `id`; returns its loader.
pub(crate) fn ram_boot_into_loader(
    bus: &dyn Bus,
    device: Option<&str>,
    uart: &mut dyn UartHost,
    via: Via,
    wait: Duration,
    id: &Idblock,
    report: &dyn Report,
) -> Result<Box<dyn Loader>> {
    let found = entry::reach_maskrom(bus, device, uart, via, wait, report)?;
    entry::ram_boot(bus, device, &found, id, report)
}

/// The plan's line for the NOR.
pub(crate) fn nor_plan_line(path: &Path, id: &Idblock, nor: &NorProbe) -> String {
    format!(
        "  - write the bootloader to the SPI NOR: env ({}), idblock {} ({}, sha256 {}){}\n",
        crate::env::LEAFKVM_MTDPARTS,
        path.display(),
        Size(id.data().len() as u64),
        &id.sha256()[..16],
        if nor.config_needs_erase() {
            ", and erase the config region (its layout was different)"
        } else {
            ""
        }
    )
}

/// Write the bootloader to the NOR, Ctrl-C deferred until it is done.
pub(crate) fn write_nor(
    loader: &mut dyn Loader,
    nor: &NorProbe,
    id: &Idblock,
    report: &dyn Report,
) -> Result<()> {
    report.stage("Writing the bootloader to the SPI NOR");
    crate::interrupt::critical(|| nor::write_bootloader(loader, nor, id, report))
}

/// Read the board's state; the loader stays selected on the SD card.
fn probe_board(loader: &mut dyn Loader, want_nor: bool) -> Result<(Option<NorProbe>, SdProbe)> {
    let nor = if want_nor {
        Some(nor::probe(loader)?)
    } else {
        None
    };
    let sd = sd::probe(loader)?;
    Ok((nor, sd))
}

fn plan_text(
    opts: &Options,
    idblock: Option<&Idblock>,
    nor: Option<&NorProbe>,
    sd: &SdProbe,
    plan: &SdPlan,
    image: &Image,
) -> String {
    let mut t = String::from("About to:\n");
    if let (Some(id), Some(nor), Some(path)) = (idblock, nor, &opts.idblock) {
        t += &nor_plan_line(path, id, nor);
    }
    if let Some(layout) = &plan.wipe {
        t += &format!(
            "  - ERASE THE WHOLE SD CARD ({}) and re-partition it: rootfs_a and rootfs_b {} \
             each, userdata {} (all data on the board is lost: settings, keys, files)\n",
            Size(sd.sectors * layout::SECTOR),
            Size(layout.rootfs_a.bytes()),
            Size(layout.userdata.bytes())
        );
    }
    let label = image
        .fs
        .as_ref()
        .map(|f| format!("{} {:?}", f.fs, f.label))
        .unwrap_or_else(|| "unknown filesystem".into());
    t += &format!(
        "  - write {} to {}: {}, {}; read it back\n",
        image.origin,
        plan.target,
        Size(image.size),
        label
    );
    t += &format!(
        "  - make {} the active slot{}\n",
        plan.target,
        match plan.previous {
            Some(p) if plan.wipe.is_none() => format!(" (now {p}, which stays as the fallback)"),
            _ => String::new(),
        }
    );
    if !opts.no_reset {
        t += "  - reboot the board into it\n";
    }
    if plan.wipe.is_none() && idblock.is_none() {
        t += "The partition table and userdata are left alone.\n";
    }
    t += "Keep the board powered and connected until leaflash is done.";
    t
}

/// Run the whole install.
pub fn run(opts: &Options, env: &mut Env) -> Result<()> {
    let report = env.report;

    // Everything that can be checked offline, before touching the board.
    let idblock = match &opts.idblock {
        Some(path) => Some(load_idblock(path, report)?),
        None => None,
    };
    let local = match &opts.rootfs {
        Some(path) => Some(Image::inspect(path, path.display().to_string())?),
        None => None,
    };
    if let Some(image) = &local {
        if image.size == 0 {
            bail!("{} is empty", image.path.display());
        }
        // What can be checked without the board: is it firmware at all.
        check_image(
            image,
            None,
            opts.version,
            None,
            opts.force,
            &crate::report::Quiet,
        )?;
    }

    // Into loader mode (through a RAM boot of the new bootloader, if any).
    let mut loader = match &idblock {
        Some(id) => ram_boot_into_loader(
            env.bus,
            opts.device.as_deref(),
            env.uart,
            opts.maskrom_via,
            opts.wait,
            id,
            report,
        )?,
        None => entry::reach_loader(env.bus, opts.device.as_deref(), env.uart, opts.wait, report)?,
    };
    let loader = &mut *loader;
    let board = identify(loader, report)?;
    let (nor_probe, sd_probe) = probe_board(loader, idblock.is_some())?;
    if let Some(nor) = &nor_probe {
        report.stage(&nor.describe());
    }
    report.stage(&sd_probe.describe());

    let image = match local {
        Some(image) => {
            check_image(
                &image,
                board.provision.and_then(|p| p.hw_version()),
                opts.version,
                None,
                opts.force,
                report,
            )?;
            image
        }
        None => server_image(opts, env, loader, &board)?,
    };
    let plan = plan_sd(&sd_probe, opts.wipe, opts.rootfs_size, image.size)?;
    let text = plan_text(
        opts,
        idblock.as_ref(),
        nor_probe.as_ref(),
        &sd_probe,
        &plan,
        &image,
    );
    report.stage(&text);
    if opts.dry_run {
        report.stage("Dry run: nothing was written. The board stays in loader mode.");
        return Ok(());
    }
    if !opts.yes && !(env.confirm)("Go ahead?")? {
        bail!("cancelled; nothing was written");
    }

    if let (Some(id), Some(nor)) = (&idblock, &nor_probe) {
        write_nor(loader, nor, id, report)?;
    }
    if plan.wipe.is_some() {
        report.stage("Erasing and partitioning the SD card");
        sd::wipe(loader, opts.rootfs_size, report)?;
    }
    report.stage(&format!("Writing the firmware to {}", plan.target));
    sd::write_image(loader, plan.span, &image.path, plan.target.name(), report)?;
    let partuuid = sd::activate(loader, plan.target, report)?;
    report.stage(&format!("{} is now the active slot", plan.target));

    if opts.no_reset {
        report.stage("Done; the board stays in loader mode (--no-reset).");
        return Ok(());
    }
    report.stage("Rebooting the board");
    loader.reset(ResetTarget::Normal)?;
    let expect = Expect::Firmware {
        label: image.fs.as_ref().map(|f| f.label.clone()),
        partuuid,
    };
    post_check(opts.post_check, env.bus, env.uart, report, &board, &expect)
}

/// What the board should run after the reboot.
pub(crate) enum Expect {
    /// The image just installed, from the slot just activated.
    Firmware {
        label: Option<String>,
        partuuid: String,
    },
    /// Whatever it had (only the bootloader changed).
    AnySystem,
}

/// After the reboot: did the board come up (on the new firmware)?
pub(crate) fn post_check(
    mode: PostCheck,
    bus: &dyn Bus,
    uart: &mut dyn UartHost,
    report: &dyn Report,
    board: &Board,
    expect: &Expect,
) -> Result<()> {
    let mode = match mode {
        PostCheck::Auto if uart.port().is_some() => PostCheck::Uart,
        PostCheck::Auto => PostCheck::Usb,
        m => m,
    };
    match mode {
        PostCheck::None | PostCheck::Auto => {
            report.stage("Done.");
            Ok(())
        }
        PostCheck::Usb => {
            report.stage("Waiting for the board's system to come up on USB...");
            let polls = 900; // 90 s
            for _ in 0..polls {
                // The gadget's serial is the device id (Windows may show it
                // upper-case, or only its first half).
                let ours = |s: &str| {
                    s.eq_ignore_ascii_case(&board.device_id)
                        || s.eq_ignore_ascii_case(&board.serial)
                };
                if bus
                    .gadgets()?
                    .iter()
                    .any(|g| g.serial.as_deref().is_some_and(ours))
                {
                    report.stage(&format!(
                        "Done: the board is up (USB serial {}).",
                        board.device_id
                    ));
                    return Ok(());
                }
                bus.sleep(bus::POLL);
            }
            if crate::platform::is_wsl() {
                report.stage(
                    "warning: the board's system did not show up on USB within 90 s; under WSL \
                     its USB device stays with Windows unless usbipd attaches it, so this is \
                     expected. Check the board itself.",
                );
                return Ok(());
            }
            bail!(
                "the writes were verified, but the board's system did not show up on USB within \
                 90 s; check the board (its display, or its debug UART)"
            )
        }
        PostCheck::Uart => {
            report.stage("Waiting for the board's system on the console...");
            let (out, _) = uart
                .run(
                    "get-system-version; cat /proc/cmdline",
                    Duration::from_secs(30),
                )
                .context(
                    "the writes were verified, but logging in on the console after the reboot \
                     failed",
                )?;
            let running = out
                .lines()
                .find_map(|l| l.trim().strip_prefix("FIRMWARE_LABEL="))
                .map(str::to_owned);
            let root = out
                .split_whitespace()
                .find_map(|w| w.strip_prefix("root=PARTUUID="))
                .map(str::to_ascii_lowercase);
            let (want, partuuid) = match expect {
                Expect::AnySystem => {
                    report.stage(&format!(
                        "Done: the board is up, running {} from PARTUUID {}.",
                        running.as_deref().unwrap_or("an unlabelled system"),
                        root.as_deref().unwrap_or("?")
                    ));
                    return Ok(());
                }
                Expect::Firmware { label, partuuid } => (label, partuuid),
            };
            if let Some(label) = &running
                && running == *want
                && root.as_deref() == Some(partuuid.as_str())
            {
                report.stage(&format!(
                    "Done: the board runs {label} from the new slot (PARTUUID {partuuid})."
                ));
                return Ok(());
            }
            bail!(
                "the board came up, but not on the new firmware: it runs {:?} from PARTUUID {:?}, \
                 expected {:?} from {partuuid}",
                running,
                root,
                want
            )
        }
    }
}

/// Ask on the terminal; refuse without one.
pub fn terminal_confirm(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("refusing to write without a terminal to confirm on; pass -y to go ahead");
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Ask a question that needs a typed `yes` (for erasing everything).
pub fn terminal_confirm_strong(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("refusing to erase without a terminal to confirm on; pass -y to go ahead");
    }
    print!("{question} Type yes to continue: ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim() == "yes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FakeBus, FakeUartHost, Mode, Op, SD_SECTORS, SERIAL, World};
    use crate::layout::{DEFAULT_ROOTFS_SIZE, USERDATA_MAGIC};
    use crate::prod::tests::FakeProd;
    use crate::report::Recorder;
    use std::cell::RefCell;

    fn image_file(label: &str, len: usize) -> PathBuf {
        let mut data = crate::fsinfo::tests::erofs_head(label);
        data.resize(len, 0);
        for (i, b) in data.iter_mut().enumerate().skip(4096) {
            *b = (i % 249) as u8;
        }
        let path = std::env::temp_dir().join(format!(
            "leaflash-install-{}-{}.img",
            std::process::id(),
            fastrand::u32(..)
        ));
        std::fs::write(&path, data).unwrap();
        path
    }

    fn opts() -> Options {
        Options {
            device: None,
            idblock: None,
            rootfs: None,
            wipe: false,
            rootfs_size: DEFAULT_ROOTFS_SIZE,
            channel: "stable".into(),
            version: None,
            maskrom_via: Via::Auto,
            post_check: PostCheck::Usb,
            no_reset: false,
            yes: true,
            dry_run: false,
            force: false,
            wait: Duration::from_secs(5),
        }
    }

    /// A card already flashed the standard way, rootfs_a active.
    fn flashed_world(mode: Mode) -> World {
        let bus = FakeBus::new(World::new(Mode::Loader));
        {
            let found = bus.scan().unwrap().remove(0);
            let mut l = bus.open_loader(&found).unwrap();
            let r = Recorder::default();
            let layout = sd::wipe(&mut *l, DEFAULT_ROOTFS_SIZE, &r).unwrap();
            let img = image_file("lks-0002-0036se", 300_000);
            sd::write_image(&mut *l, layout.rootfs_a, &img, "rootfs_a", &r).unwrap();
            sd::activate(&mut *l, Slot::A, &r).unwrap();
            std::fs::remove_file(img).ok();
        }
        let mut w = std::rc::Rc::try_unwrap(bus.world)
            .ok()
            .unwrap()
            .into_inner();
        // userdata is in use now.
        let layout = Layout::standard(SD_SECTORS, DEFAULT_ROOTFS_SIZE).unwrap();
        w.sd.insert(layout.userdata.first, vec![0xEE; 512]);
        w.ops.clear();
        w.mode = mode;
        w
    }

    struct Harness {
        bus: FakeBus,
        prod: FakeProd,
        image: PathBuf,
        uart: FakeUartHost,
        answers: RefCell<Vec<bool>>,
        report: Recorder,
    }

    impl Harness {
        fn new(world: World, label: &str) -> Harness {
            Harness::with_size(world, label, 1_000_000)
        }

        fn with_size(world: World, label: &str, size: usize) -> Harness {
            let image = image_file(label, size);
            let hash = blake3::hash(&std::fs::read(&image).unwrap())
                .to_hex()
                .to_string();
            let key = world.key;
            let bus = FakeBus::new(world);
            let uart = FakeUartHost::new(bus.world.clone());
            Harness {
                prod: FakeProd::new(key, &crate::otp::device_id(SERIAL), &hash),
                bus,
                image,
                uart,
                answers: RefCell::new(vec![]),
                report: Recorder::default(),
            }
        }

        fn run(&mut self, opts: &Options, with_uart: bool) -> Result<()> {
            let image = self.image.clone();
            let fetch =
                move |_url: &str, _hash: &str, _typ: &str, _r: &dyn Report| Ok(image.clone());
            let answers = &self.answers;
            let mut confirm = |_q: &str| Ok(answers.borrow_mut().pop().unwrap_or(false));
            let mut no_uart = crate::entry::NoUart;
            let uart: &mut dyn UartHost = if with_uart {
                &mut self.uart
            } else {
                &mut no_uart
            };
            let mut env = Env {
                bus: &self.bus,
                prod: &self.prod,
                uart,
                fetch: &fetch,
                confirm: &mut confirm,
                report: &self.report,
            };
            run(opts, &mut env)
        }

        fn world(&self) -> std::cell::Ref<'_, World> {
            self.bus.world.borrow()
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            std::fs::remove_file(&self.image).ok();
        }
    }

    #[test]
    fn default_install_goes_to_the_other_slot() {
        let mut h = Harness::new(flashed_world(Mode::Loader), "lks-0002-0037se");
        h.run(&opts(), false).unwrap();
        let w = h.world();
        let layout = Layout::standard(SD_SECTORS, DEFAULT_ROOTFS_SIZE).unwrap();
        // rootfs_b got the image, rootfs_a and userdata were left alone.
        let data = std::fs::read(&h.image).unwrap();
        assert_eq!(w.sd_bytes(layout.rootfs_b.first, data.len()), data);
        assert_eq!(w.sd_sector(layout.userdata.first), vec![0xEE; 512]);
        assert_eq!(w.booted().unwrap().0, "lks-0002-0037se");
        for op in w.changes() {
            match op {
                Op::Write { lba, count, .. } => assert!(
                    (*lba >= layout.rootfs_b.first && lba + count <= layout.rootfs_b.last + 1)
                        || lba + count <= 34
                        || *lba >= SD_SECTORS - 33,
                    "{op:?}"
                ),
                other => panic!("unexpected {other:?}"),
            }
        }
        // The table (making rootfs_b active) was written after the image.
        let ops = w.changes();
        let last_image = ops
            .iter()
            .rposition(|op| {
                matches!(op, Op::Write { lba, .. }
                    if *lba >= layout.rootfs_b.first && *lba <= layout.rootfs_b.last)
            })
            .unwrap();
        assert!(matches!(ops.last().unwrap(), Op::Write { .. }));
        let first_table = ops
            .iter()
            .position(|op| matches!(op, Op::Write { lba, .. } if *lba < 34))
            .unwrap();
        assert!(first_table > last_image);
        assert!(w.ops.contains(&Op::Reset(ResetTarget::Normal)));
        assert_eq!(w.mode, Mode::Linux);
        let reqs = h.prod.requests.borrow().join("\n");
        assert!(reqs.contains(r#""channel":"stable""#), "{reqs}");
        assert!(reqs.contains("create-challenge"));
        assert!(h.report.text().contains("the board is up"));
    }

    #[test]
    fn second_install_goes_back_to_a() {
        let mut h = Harness::new(flashed_world(Mode::Loader), "lks-0002-0037se");
        h.run(&opts(), false).unwrap();
        // Back into loader mode for the next run.
        {
            let mut w = h.bus.world.borrow_mut();
            w.mode = Mode::Loader;
            w.ops.clear();
        }
        h.run(&opts(), false).unwrap();
        let w = h.world();
        let layout = Layout::standard(SD_SECTORS, DEFAULT_ROOTFS_SIZE).unwrap();
        let data = std::fs::read(&h.image).unwrap();
        assert_eq!(w.sd_bytes(layout.rootfs_a.first, data.len()), data);
        let (_, uuid) = w.booted().unwrap();
        drop(w);
        let mut l = {
            let f = h.bus.scan();
            assert!(f.unwrap().is_empty());
            h.bus.world.borrow_mut().mode = Mode::Loader;
            let found = h.bus.scan().unwrap().remove(0);
            h.bus.open_loader(&found).unwrap()
        };
        let p = sd::probe(&mut *l).unwrap();
        assert_eq!(p.table.unwrap().active_slot(), Some(Slot::A));
        assert_eq!(uuid.len(), 36);
    }

    #[test]
    fn wipe_repartitions_and_marks_userdata() {
        let mut h = Harness::new(flashed_world(Mode::Loader), "lks-0002-0037se");
        let mut o = opts();
        o.wipe = true;
        h.run(&o, false).unwrap();
        let w = h.world();
        let layout = Layout::standard(SD_SECTORS, DEFAULT_ROOTFS_SIZE).unwrap();
        assert!(
            w.sd_sector(layout.userdata.first)
                .starts_with(USERDATA_MAGIC)
        );
        assert!(w.sd_sector(layout.userdata.last).ends_with(USERDATA_MAGIC));
        assert_eq!(w.booted().unwrap().0, "lks-0002-0037se");
        // The whole card was erased first.
        assert!(matches!(w.changes()[0], Op::Erase { lba: 0, .. }));
        assert!(h.report.text().contains("ERASE THE WHOLE SD CARD"));
    }

    #[test]
    fn idblock_over_uart_from_linux() {
        let mut h = Harness::new(flashed_world(Mode::Linux), "lks-0002-0037se");
        let idb = std::env::temp_dir().join(format!("leaflash-idb-{}", fastrand::u32(..)));
        std::fs::write(&idb, crate::idblock::tests::synthetic()).unwrap();
        let mut o = opts();
        o.idblock = Some(idb.clone());
        o.maskrom_via = Via::Uart;
        o.post_check = PostCheck::Uart;
        h.run(&o, true).unwrap();
        let w = h.world();
        // UART reset, the download, then the NOR writes, then the SD.
        let first = |f: &dyn Fn(&Op) -> bool| w.ops.iter().position(f).unwrap();
        let uart = first(&|op| matches!(op, Op::UartReset { maskrom: true }));
        let download = first(&|op| matches!(op, Op::Download(0x472, _)));
        let nor_write = first(&|op| matches!(op, Op::Write { medium: 9, .. }));
        let sd_write = first(&|op| matches!(op, Op::Write { medium: 2, .. }));
        assert!(uart < download && download < nor_write && nor_write < sd_write);
        assert!(!w.maskrom_poisoned);
        assert_eq!(&w.nor[..65536], &crate::env::leafkvm()[..]);
        assert_eq!(
            w.areas.iter().map(|a| a.0).collect::<Vec<_>>(),
            [0x471, 0x471, 0x472]
        );
        assert!(
            h.report.text().contains("from the new slot"),
            "{}",
            h.report.text()
        );
        std::fs::remove_file(idb).ok();
    }

    #[test]
    fn idblock_over_usb_from_the_loader() {
        let mut h = Harness::new(flashed_world(Mode::Loader), "lks-0002-0037se");
        let idb = std::env::temp_dir().join(format!("leaflash-idb-{}", fastrand::u32(..)));
        std::fs::write(&idb, crate::idblock::tests::synthetic()).unwrap();
        let mut o = opts();
        o.idblock = Some(idb.clone());
        o.maskrom_via = Via::Usb;
        h.run(&o, false).unwrap();
        let w = h.world();
        assert!(w.ops.contains(&Op::Reset(ResetTarget::MaskRom)));
        assert!(w.ops.iter().any(|op| matches!(op, Op::Download(0x472, _))));
        assert!(!w.maskrom_poisoned);
        std::fs::remove_file(idb).ok();
    }

    #[test]
    fn idblock_from_linux_via_console() {
        let mut h = Harness::new(flashed_world(Mode::Linux), "lks-0002-0037se");
        let idb = std::env::temp_dir().join(format!("leaflash-idb-{}", fastrand::u32(..)));
        std::fs::write(&idb, crate::idblock::tests::synthetic()).unwrap();
        let mut o = opts();
        o.idblock = Some(idb.clone());
        o.maskrom_via = Via::Console;
        o.dry_run = true;
        h.run(&o, true).unwrap();
        assert!(h.uart.commands.iter().any(|c| c.contains("devmem")));
        // A dry run RAM-boots (harmless) but writes nothing.
        assert!(h.world().changes().is_empty());
        std::fs::remove_file(idb).ok();
    }

    #[test]
    fn nothing_is_written_without_a_yes() {
        let mut h = Harness::new(flashed_world(Mode::Loader), "lks-0002-0037se");
        let mut o = opts();
        o.yes = false;
        h.answers.borrow_mut().push(false);
        let err = h.run(&o, false).unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"));
        assert!(h.world().changes().is_empty());
        o.dry_run = true;
        h.run(&o, false).unwrap();
        assert!(h.world().changes().is_empty());
    }

    #[test]
    fn unprovisioned_board_is_refused_before_anything() {
        let mut world = flashed_world(Mode::Loader);
        world.provision = [0; 16];
        let mut h = Harness::new(world, "lks-0002-0037se");
        let err = h.run(&opts(), false).unwrap_err();
        assert!(format!("{err:#}").contains("not provisioned"), "{err:#}");
        assert!(h.world().changes().is_empty());
        assert!(h.prod.requests.borrow().is_empty());
    }

    #[test]
    fn wrong_board_image_is_refused() {
        let mut h = Harness::new(flashed_world(Mode::Loader), "lks-0003-0037se");
        let err = h.run(&opts(), false).unwrap_err();
        assert!(
            format!("{err:#}").contains("firmware for board 0003"),
            "{err:#}"
        );
        assert!(h.world().changes().is_empty());
        let mut h = Harness::new(flashed_world(Mode::Loader), "lks-0002-0036se");
        let err = h.run(&opts(), false).unwrap_err();
        assert!(format!("{err:#}").contains("version 36"), "{err:#}");
        let mut h = Harness::new(flashed_world(Mode::Loader), "lks-0002-0037ne");
        let err = h.run(&opts(), false).unwrap_err();
        assert!(format!("{err:#}").contains("variant ne"), "{err:#}");
    }

    #[test]
    fn maskrom_board_is_never_talked_to() {
        let mut h = Harness::new(flashed_world(Mode::MaskRom), "lks-0002-0037se");
        let err = h.run(&opts(), false).unwrap_err();
        assert!(format!("{err:#}").contains("mask ROM"), "{err:#}");
        let w = h.world();
        assert!(w.ops.is_empty());
        assert!(!w.maskrom_poisoned);
    }

    #[test]
    fn interrupted_write_then_rerun() {
        let mut world = flashed_world(Mode::Loader);
        // Fail in the middle of the rootfs write (the image is three chunks).
        let layout = Layout::standard(SD_SECTORS, DEFAULT_ROOTFS_SIZE).unwrap();
        world.faults.fail_write_at = Some(layout.rootfs_b.first + 2048);
        let mut h = Harness::with_size(world, "lks-0002-0037se", 3_000_000);
        assert!(h.run(&opts(), false).is_err());
        {
            let w = h.world();
            // Still boots the old slot.
            assert_eq!(w.booted().unwrap().0, "lks-0002-0036se");
        }
        // The loader is still there (the host gave up, the board did not).
        assert_eq!(h.world().mode, Mode::Loader);
        h.run(&opts(), false).unwrap();
        assert_eq!(h.world().booted().unwrap().0, "lks-0002-0037se");
    }

    #[test]
    fn a_local_non_firmware_image_is_refused_offline() {
        let mut h = Harness::new(flashed_world(Mode::Linux), "lks-0002-0037se");
        let junk = std::env::temp_dir().join(format!("leaflash-junk-{}", fastrand::u32(..)));
        std::fs::write(&junk, vec![0x42u8; 100_000]).unwrap();
        let mut o = opts();
        o.rootfs = Some(junk.clone());
        let err = h.run(&o, true).unwrap_err();
        assert!(format!("{err:#}").contains("neither an EROFS"), "{err:#}");
        // The board was not even asked for loader mode.
        assert!(h.uart.commands.is_empty());
        assert_eq!(h.world().mode, Mode::Linux);
        std::fs::remove_file(junk).ok();
    }

    #[test]
    fn plans() {
        let probe = |layout: Option<Layout>, active: Active| SdProbe {
            sectors: SD_SECTORS,
            table: Ok(layout::CardTable {
                partitions: vec![],
                layout,
                active,
            }),
            slots: vec![],
        };
        let l = Layout::standard(SD_SECTORS, DEFAULT_ROOTFS_SIZE).unwrap();
        let p = plan_sd(
            &probe(Some(l), Active::Slot(Slot::B)),
            false,
            DEFAULT_ROOTFS_SIZE,
            100,
        )
        .unwrap();
        assert_eq!((p.target, p.previous), (Slot::A, Some(Slot::B)));
        let p = plan_sd(
            &probe(Some(l), Active::None),
            false,
            DEFAULT_ROOTFS_SIZE,
            100,
        )
        .unwrap();
        assert_eq!(p.target, Slot::A);
        assert!(plan_sd(&probe(None, Active::None), false, DEFAULT_ROOTFS_SIZE, 100).is_err());
        assert!(
            plan_sd(
                &probe(Some(l), Active::Other("userdata".into())),
                false,
                DEFAULT_ROOTFS_SIZE,
                100
            )
            .is_err()
        );
        assert!(
            plan_sd(
                &probe(Some(l), Active::Slot(Slot::A)),
                false,
                DEFAULT_ROOTFS_SIZE,
                l.rootfs_b.bytes() + 1
            )
            .is_err()
        );
        let p = plan_sd(&probe(None, Active::None), true, DEFAULT_ROOTFS_SIZE, 100).unwrap();
        assert_eq!((p.target, p.wipe), (Slot::A, Some(l)));
    }
}
