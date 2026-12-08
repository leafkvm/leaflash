//! `leaflash switch-rootfs`: make the other slot the one that boots.

use anyhow::{Result, bail};
use clap::Args;

use crate::device;
use crate::flash::Partition;
use crate::layout::{Active, CardTable, Slot};
use crate::media;
use crate::report::Cli;
use crate::sd;

#[derive(Debug, Args, Clone)]
pub struct SwitchRootfsArgs {
    /// The board, as <port> or <bus>:<address>, when more than one
    /// Rockchip device is attached.
    #[arg(short, long)]
    pub device: Option<String>,
    /// Slot to make active. Without it, the one that is not active now
    /// (rootfs_a, with a warning, when neither is).
    #[arg(short = 'p', long, value_parser = parse_partition)]
    pub partition: Option<Partition>,
}

fn parse_partition(s: &str) -> Result<Partition, String> {
    match s {
        "rootfs_a" | "a" | "A" => Ok(Partition::RootfsA),
        "rootfs_b" | "b" | "B" => Ok(Partition::RootfsB),
        other => Err(format!(
            "expected rootfs_a or rootfs_b for switch-rootfs, got {other}"
        )),
    }
}

pub fn run(args: SwitchRootfsArgs) -> Result<()> {
    let mut loader = device::open(args.device.as_deref())?;
    let loader = &mut *loader;
    media::require_capabilities(loader)?;
    let probe = sd::probe(loader)?;
    let table: CardTable = match probe.table {
        Ok(t) if t.layout.is_some() => t,
        _ => bail!(
            "the SD card does not have a LeafKVM A/B layout (rootfs_a, rootfs_b, userdata); \
             flash one with `leaflash install --wipe` or `leaflash flash` first"
        ),
    };
    let current = table.active.clone();
    let target = match args.partition {
        Some(Partition::RootfsA) => Slot::A,
        Some(Partition::RootfsB) => Slot::B,
        Some(Partition::Both) => bail!("switch-rootfs only supports rootfs_a or rootfs_b"),
        None => match &current {
            Active::Slot(s) => s.other(),
            _ => {
                eprintln!("warning: neither rootfs slot is active; defaulting to rootfs_a");
                Slot::A
            }
        },
    };
    let both = table.partitions.iter().filter(|p| p.3).count();
    println!(
        "Active slot: {} -> switching to {target}",
        match &current {
            Active::Slot(s) => s.to_string(),
            Active::Other(n) => n.clone(),
            Active::None => "none".into(),
        }
    );
    if current == Active::Slot(target) && both == 1 {
        println!("Nothing to do; {target} is already the only active slot.");
        return Ok(());
    }
    sd::activate(loader, target, &Cli)?;
    println!("Done. Next boot will use {target}.");
    Ok(())
}
