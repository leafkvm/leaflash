use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

mod board;
mod bootloader;
mod bus;
mod device;
mod download;
mod entry;
mod env;
#[cfg(test)]
mod fake;
mod flash;
mod fsinfo;
mod idblock;
mod info;
mod install;
mod interrupt;
mod layout;
mod media;
mod nor;
mod otp;
mod platform;
mod prod;
mod report;
mod sd;
mod sparse;
mod switch_rootfs;
mod tui;
mod uart;
mod usb;

use bus::Bus;
use entry::{RealUart, UartHost, Via};
use report::Report;

#[derive(Parser)]
#[command(name = "leaflash", version, about = "Flashing CLI for LeafKVM")]
struct Cli {
    #[command(subcommand)]
    command: Top,
}

#[derive(Subcommand)]
enum Top {
    /// Install firmware on a board in loader mode (the latest stable release
    /// for it, from the LeafKVM firmware server)
    #[command(alias = "i")]
    Install(InstallArgs),
    /// Show the boards on USB and, for one in loader mode, its state (read-only)
    Info(TargetArgs),
    /// Reset the board: into its system, the mask ROM or loader mode
    Reset(ResetArgs),
    /// Write a bootloader image to the SPI NOR only, RAM-booting it from the
    /// mask ROM first; the SD card is not touched (internal)
    Bootloader(BootloaderArgs),
    /// SPI NOR tools
    #[command(subcommand)]
    Nor(NorCommand),
    /// Load a bootloader image into RAM through the mask ROM (internal)
    RamBoot(RamBootArgs),
    /// Flash a local image to an SD card slot (developer path)
    #[command(alias = "f", alias = "sd")]
    Flash(flash::FlashArgs),
    /// Switch the bootable rootfs slot (rootfs_a <-> rootfs_b)
    #[command(alias = "sw", alias = "switch")]
    SwitchRootfs(switch_rootfs::SwitchRootfsArgs),
    /// Interactive TUI for flashing a local image
    #[command(alias = "t")]
    Tui,
    /// Print udev rules that give the logged-in user access to the board (Linux)
    UdevRules,
    /// Run a command on the board's Linux console over its debug UART (internal)
    Console {
        /// The debug UART (the one CH340 found if omitted)
        #[arg(long)]
        uart: Option<String>,
        /// Seconds to wait for the command
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        /// The command line
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,
    },
}

#[derive(Args, Clone)]
struct TargetArgs {
    /// The board, as <port> (e.g. 1-2) or <bus>:<address>, when more than
    /// one Rockchip device is attached (see `leaflash info`)
    #[arg(short, long)]
    device: Option<String>,
    /// Use the board's debug UART: a port (/dev/ttyUSB0, COM4), or the one
    /// CH340 found when given without a value
    #[arg(long, num_args = 0..=1, default_missing_value = "auto", value_name = "PORT")]
    uart: Option<String>,
}

#[derive(Args)]
struct InstallArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// Factory reset: erase the whole SD card and re-partition it (all data
    /// on the board is lost), then install into rootfs_a
    #[arg(long)]
    wipe: bool,
    /// Slot size for --wipe
    #[arg(long, value_parser = layout::parse_size, default_value = "512MiB")]
    rootfs_size: u64,
    /// Firmware channel
    #[arg(long, default_value = prod::DEFAULT_CHANNEL)]
    channel: String,
    /// A specific firmware version instead of the channel's
    #[arg(long)]
    version: Option<i64>,
    /// Firmware server
    #[arg(long, default_value = prod::DEFAULT_SERVER)]
    server: String,
    /// Install this local image instead of the server's (internal)
    #[arg(long, value_name = "FILE")]
    rootfs: Option<PathBuf>,
    /// First write this bootloader image to the SPI NOR, RAM-booting it
    /// from the mask ROM (internal)
    #[arg(long, value_name = "FILE")]
    idblock: Option<PathBuf>,
    /// How to get into the mask ROM for --idblock
    #[arg(long, value_enum, default_value = "auto")]
    maskrom_via: Via,
    /// How to check the board came up afterwards
    #[arg(long, value_enum, default_value = "auto")]
    post_check: install::PostCheck,
    /// Leave the board in loader mode afterwards
    #[arg(long)]
    no_reset: bool,
    /// Do not ask for confirmation
    #[arg(short = 'y', long)]
    yes: bool,
    /// Show what would be done; write nothing
    #[arg(long)]
    dry_run: bool,
    /// Install even if the image's label does not match the board
    #[arg(long)]
    force: bool,
    /// Seconds to wait for the board to show up
    #[arg(long, default_value_t = 120)]
    wait: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ResetTo {
    Normal,
    Maskrom,
    Loader,
}

#[derive(Args)]
struct ResetArgs {
    /// What to reset into
    #[arg(value_enum, default_value = "normal")]
    to: ResetTo,
    #[command(flatten)]
    target: TargetArgs,
    /// How: over USB (the board in loader mode), the UART's reset lines, or
    /// the board's Linux console (needs --uart for the last two)
    #[arg(long, value_enum, default_value = "auto")]
    via: Via,
}

#[derive(Subcommand)]
enum NorCommand {
    /// Save the whole SPI NOR to a file (read-only)
    Dump {
        #[command(flatten)]
        target: TargetArgs,
        /// Output file
        #[arg(short, long)]
        output: PathBuf,
    },
}

#[derive(Args)]
struct BootloaderArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// The bootloader image (RKNS idblock)
    #[arg(long, value_name = "FILE")]
    idblock: PathBuf,
    /// How to get into the mask ROM
    #[arg(long, value_enum, default_value = "auto")]
    maskrom_via: Via,
    /// How to check the board came up afterwards
    #[arg(long, value_enum, default_value = "auto")]
    post_check: install::PostCheck,
    /// Leave the board in loader mode afterwards
    #[arg(long)]
    no_reset: bool,
    /// Do not ask for confirmation
    #[arg(short = 'y', long)]
    yes: bool,
    /// Show what would be done; write nothing
    #[arg(long)]
    dry_run: bool,
    /// Seconds to wait for the board to show up
    #[arg(long, default_value_t = 120)]
    wait: u64,
}

#[derive(Args)]
struct RamBootArgs {
    #[command(flatten)]
    target: TargetArgs,
    /// The bootloader image (RKNS idblock)
    #[arg(long, value_name = "FILE")]
    idblock: PathBuf,
    #[arg(long, value_enum, default_value = "auto")]
    maskrom_via: Via,
    #[arg(long, default_value_t = 120)]
    wait: u64,
}

const UDEV_RULES: &str = r#"# /etc/udev/rules.d/70-leafkvm.rules: LeafKVM boards for the logged-in user.
# Rockchip mask ROM and loader mode (rockusb).
SUBSYSTEM=="usb", ATTR{idVendor}=="2207", MODE="0660", GROUP="plugdev", TAG+="uaccess"
# The board's debug UART (CH340K); keep ModemManager off it: probing toggles
# the modem lines, which reset the board.
SUBSYSTEM=="tty", ATTRS{idVendor}=="1a86", ATTRS{idProduct}=="7522", GROUP="plugdev", TAG+="uaccess", ENV{ID_MM_DEVICE_IGNORE}="1"
"#;

fn uart_host(arg: Option<&str>) -> Result<Box<dyn UartHost>> {
    Ok(match RealUart::from_arg(arg)? {
        Some(u) => Box::new(u),
        None => Box::new(entry::NoUart),
    })
}

fn install(args: InstallArgs) -> Result<()> {
    let report = report::Cli;
    let opts = install::Options {
        device: args.target.device.clone(),
        idblock: args.idblock,
        rootfs: args.rootfs,
        wipe: args.wipe,
        rootfs_size: args.rootfs_size,
        channel: args.channel,
        version: args.version,
        maskrom_via: args.maskrom_via,
        post_check: args.post_check,
        no_reset: args.no_reset,
        yes: args.yes,
        dry_run: args.dry_run,
        force: args.force,
        wait: Duration::from_secs(args.wait),
    };
    let strong = opts.wipe || opts.idblock.is_some();
    let mut uart = uart_host(args.target.uart.as_deref())?;
    let prod = prod::HttpProd::new(&args.server);
    let mut confirm = |q: &str| {
        if strong {
            install::terminal_confirm_strong(q)
        } else {
            install::terminal_confirm(q)
        }
    };
    let mut env = install::Env {
        bus: &usb::UsbBus,
        prod: &prod,
        uart: &mut *uart,
        fetch: &download::fetch,
        confirm: &mut confirm,
        report: &report,
    };
    install::run(&opts, &mut env)
}

fn bootloader(args: BootloaderArgs) -> Result<()> {
    let opts = bootloader::Options {
        device: args.target.device.clone(),
        idblock: args.idblock,
        maskrom_via: args.maskrom_via,
        post_check: args.post_check,
        no_reset: args.no_reset,
        yes: args.yes,
        dry_run: args.dry_run,
        wait: Duration::from_secs(args.wait),
    };
    let mut uart = uart_host(args.target.uart.as_deref())?;
    let mut confirm = install::terminal_confirm_strong;
    let mut env = bootloader::Env {
        bus: &usb::UsbBus,
        uart: &mut *uart,
        confirm: &mut confirm,
        report: &report::Cli,
    };
    bootloader::run(&opts, &mut env)
}

fn reset(args: ResetArgs) -> Result<()> {
    let report = report::Cli;
    let bus = usb::UsbBus;
    let device = args.target.device.as_deref();
    let mut uart = uart_host(args.target.uart.as_deref())?;
    let found = bus::find_one(&bus, device)?;
    let on_usb = found.as_ref().is_some_and(|f| f.kind == bus::Kind::Loader);
    let via = match args.via {
        Via::Auto if on_usb => Via::Usb,
        Via::Auto if uart.port().is_some() => {
            if args.to == ResetTo::Loader {
                Via::Console
            } else {
                Via::Uart
            }
        }
        Via::Auto => match &found {
            Some(f) => bail!(
                "{} cannot be reset over USB; pass --uart to use its debug UART",
                f.describe()
            ),
            None => bail!("no board in loader mode on USB; pass --uart to use its debug UART"),
        },
        v => v,
    };
    match via {
        Via::Usb => {
            let Some(f) = found.filter(|f| f.kind == bus::Kind::Loader) else {
                bail!("--via usb needs the board in loader mode");
            };
            let target = match args.to {
                ResetTo::Normal => board::ResetTarget::Normal,
                ResetTo::Maskrom => board::ResetTarget::MaskRom,
                ResetTo::Loader => board::ResetTarget::Loader,
            };
            bus.open_loader(&f)?.reset(target)?;
            report.stage(&format!("Reset into {target} requested."));
            let want = match args.to {
                ResetTo::Normal => return Ok(()),
                ResetTo::Maskrom => bus::Kind::MaskRom,
                ResetTo::Loader => bus::Kind::Loader,
            };
            bus::wait_gone(&bus, &f.port, Duration::from_secs(5))?;
            wait_and_report(&bus, entry::track(device), want, &report)
        }
        Via::Uart => {
            if args.to == ResetTo::Loader {
                bail!("the reset lines cannot select loader mode; use --via console");
            }
            uart.reset(args.to == ResetTo::Maskrom)?;
            report.stage("Reset through the UART's reset lines.");
            if args.to == ResetTo::Maskrom {
                wait_and_report(&bus, entry::track(device), bus::Kind::MaskRom, &report)?;
            }
            Ok(())
        }
        Via::Console => {
            let cmd = match args.to {
                ResetTo::Normal => "reboot",
                ResetTo::Loader => "reboot loader",
                ResetTo::Maskrom => uart::MASKROM_DEVMEM,
            };
            uart.fire(cmd)?;
            report.stage(&format!("Sent {cmd:?} on the console."));
            match args.to {
                ResetTo::Normal => Ok(()),
                ResetTo::Loader => {
                    wait_and_report(&bus, entry::track(device), bus::Kind::Loader, &report)
                }
                ResetTo::Maskrom => {
                    wait_and_report(&bus, entry::track(device), bus::Kind::MaskRom, &report)
                }
            }
        }
        Via::Auto => unreachable!(),
    }
}

fn wait_and_report(
    bus: &dyn bus::Bus,
    device: Option<&str>,
    kind: bus::Kind,
    report: &dyn Report,
) -> Result<()> {
    let timeout = if kind == bus::Kind::Loader {
        entry::LOADER_TIMEOUT
    } else {
        entry::MASKROM_TIMEOUT
    };
    match bus::wait_for(bus, device, kind, timeout)? {
        Some(f) => {
            report.stage(&format!("Now: {}", f.describe()));
            Ok(())
        }
        None => bail!(
            "the board did not show up as {kind} within {} s",
            timeout.as_secs()
        ),
    }
}

fn nor_dump(target: TargetArgs, output: PathBuf) -> Result<()> {
    let report = report::Cli;
    let mut loader = device::open(target.device.as_deref())?;
    media::require_capabilities(&mut *loader)?;
    let data = nor::dump(&mut *loader, &report)?;
    std::fs::write(&output, &data).with_context(|| format!("writing {}", output.display()))?;
    let probe = nor::probe(&mut *loader)?;
    report.stage(&format!(
        "Saved {} bytes to {} (sha256 {}). {}",
        data.len(),
        output.display(),
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&data)),
        probe.describe()
    ));
    Ok(())
}

fn ram_boot(args: RamBootArgs) -> Result<()> {
    let report = report::Cli;
    let id = idblock::Idblock::parse(
        std::fs::read(&args.idblock)
            .with_context(|| format!("reading {}", args.idblock.display()))?,
    )?;
    report.stage(&id.describe());
    let mut uart = uart_host(args.target.uart.as_deref())?;
    let device = args.target.device.as_deref();
    let bus = usb::UsbBus;
    let found = entry::reach_maskrom(
        &bus,
        device,
        &mut *uart,
        args.maskrom_via,
        Duration::from_secs(args.wait),
        &report,
    )?;
    let mut loader = entry::ram_boot(&bus, device, &found, &id, &report)?;
    let cap = loader.capability()?;
    report.stage(&format!("Loader capabilities: {cap}"));
    Ok(())
}

fn main() -> Result<()> {
    // Die quietly on a closed pipe (`leaflash info | head`), like other tools.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    interrupt::install();
    let cli = Cli::parse();
    match cli.command {
        Top::Install(args) => install(args),
        Top::Info(t) => {
            if let Some(u) = t.uart.as_deref() {
                // Only to check it resolves; info never opens it.
                RealUart::from_arg(Some(u))?;
            }
            info::run(&usb::UsbBus, t.device.as_deref(), &report::Cli)
        }
        Top::Reset(args) => reset(args),
        Top::Nor(NorCommand::Dump { target, output }) => nor_dump(target, output),
        Top::Bootloader(args) => bootloader(args),
        Top::RamBoot(args) => ram_boot(args),
        Top::Flash(args) => flash::run(args),
        Top::SwitchRootfs(args) => switch_rootfs::run(args),
        Top::Tui => tui::run(),
        Top::UdevRules => {
            print!("{UDEV_RULES}");
            Ok(())
        }
        Top::Console {
            uart,
            timeout,
            command,
        } => {
            let mut u = RealUart {
                path: uart::pick_port(uart.as_deref())?,
            };
            let (out, status) = u.run(&command.join(" "), Duration::from_secs(timeout))?;
            println!("{out}");
            if status != 0 {
                bail!("the command exited with status {status}");
            }
            Ok(())
        }
    }
}
