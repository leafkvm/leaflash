use anyhow::Result;
use clap::{Parser, Subcommand};

mod board;
mod bus;
mod device;
#[cfg(test)]
mod fake;
mod flash;
mod fsinfo;
mod idblock;
mod interrupt;
mod layout;
mod media;
mod otp;
mod report;
mod sd;
mod sparse;
mod switch_rootfs;
mod tui;
mod usb;

#[derive(Parser)]
#[command(name = "leaflash", version, about = "Flashing CLI for LeafKVM")]
struct Cli {
    #[command(subcommand)]
    command: Top,
}

#[derive(Subcommand)]
enum Top {
    /// Flash a local image to an SD card slot (developer path)
    #[command(alias = "f", alias = "sd")]
    Flash(flash::FlashArgs),
    /// Switch the bootable rootfs slot (rootfs_a <-> rootfs_b)
    #[command(alias = "sw", alias = "switch")]
    SwitchRootfs(switch_rootfs::SwitchRootfsArgs),
    /// Interactive TUI for flashing a local image
    #[command(alias = "t")]
    Tui,
}

fn main() -> Result<()> {
    // Die quietly on a closed pipe, like other tools.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    interrupt::install();
    let cli = Cli::parse();
    match cli.command {
        Top::Flash(args) => flash::run(args),
        Top::SwitchRootfs(args) => switch_rootfs::run(args),
        Top::Tui => tui::run(),
    }
}
