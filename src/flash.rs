//! `leaflash flash`: write a local image to an SD card slot through a
//! board in loader mode (the developer's path; `install` is the user's).
//!
//! The common case is an in-place refresh that does not touch the
//! partition table or userdata. When the layout has to change (a fresh
//! card, another slot size) the card is erased and re-partitioned, which
//! needs `--allow-partition`; userdata is then marked factory-fresh so the
//! system formats it on first boot, and the slot becomes active only once
//! the image has been read back.

use std::path::PathBuf;

use anyhow::{Result, anyhow, bail, ensure};
use clap::Args;

use crate::board::{Loader, Medium, ResetTarget};
use crate::device;
use crate::layout::{self, Slot};
use crate::media;
use crate::sd;

pub use crate::layout::parse_size;
pub use crate::report::{ProgressHandle, Report};

pub const SECTOR_SIZE: u64 = layout::SECTOR;

/// Default rounding granularity the TUI uses when sizing the rootfs from
/// the image.
pub const DEFAULT_ROUND_MIB: u64 = 128;

/// Room for the GPTs and alignment when working out the largest slot.
pub const GPT_OVERHEAD_BYTES: u64 = 4 * 1024 * 1024;

/// Which slot(s) to write the image into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Partition {
    #[value(name = "rootfs_a")]
    RootfsA,
    #[value(name = "rootfs_b")]
    RootfsB,
    #[value(name = "both")]
    Both,
}

impl Partition {
    pub fn name(&self) -> &'static str {
        match self {
            Partition::RootfsA => "rootfs_a",
            Partition::RootfsB => "rootfs_b",
            Partition::Both => "both",
        }
    }

    fn slots(&self) -> Vec<Slot> {
        match self {
            Partition::RootfsA => vec![Slot::A],
            Partition::RootfsB => vec![Slot::B],
            Partition::Both => vec![Slot::A, Slot::B],
        }
    }
}

impl std::fmt::Display for Partition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Largest single rootfs (A == B) that fits on a card of the given size.
pub fn max_rootfs_bytes(total_storage_bytes: u64) -> u64 {
    total_storage_bytes.saturating_sub(GPT_OVERHEAD_BYTES) / 2
}

/// The LBA layout of the three partitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub a_start: u64,
    pub a_end: u64,
    pub b_start: u64,
    pub b_end: u64,
    pub user_start: u64,
    pub user_end: u64,
}

impl Layout {
    pub fn rootfs_size_bytes(&self) -> u64 {
        (self.a_end - self.a_start + 1) * SECTOR_SIZE
    }

    fn of(l: &layout::Layout) -> Layout {
        Layout {
            a_start: l.rootfs_a.first,
            a_end: l.rootfs_a.last,
            b_start: l.rootfs_b.first,
            b_end: l.rootfs_b.last,
            user_start: l.userdata.first,
            user_end: l.userdata.last,
        }
    }
}

/// The layout on a card, and its active slot (None when neither or both
/// rootfs slots claim it).
#[derive(Debug, Clone, Copy)]
pub struct LayoutInfo {
    pub layout: Layout,
    pub active: Option<Partition>,
}

impl LayoutInfo {
    pub fn of(table: &layout::CardTable) -> Option<LayoutInfo> {
        let l = table.layout?;
        if !table.slots_match() {
            return None;
        }
        let bootable = |name: &str| {
            table
                .partitions
                .iter()
                .any(|(_, n, _, boot)| n == name && *boot)
        };
        let active = match (bootable(layout::ROOTFS_A), bootable(layout::ROOTFS_B)) {
            (true, false) => Some(Partition::RootfsA),
            (false, true) => Some(Partition::RootfsB),
            _ => None,
        };
        Some(LayoutInfo {
            layout: Layout::of(&l),
            active,
        })
    }
}

/// The layout `flash_image` writes for a card and slot size.
pub fn expected_layout(total_sectors: u64, rootfs_size_bytes: u64) -> Result<Layout> {
    Ok(Layout::of(&layout::Layout::standard(
        total_sectors,
        rootfs_size_bytes,
    )?))
}

#[derive(Debug, Args, Clone)]
pub struct FlashArgs {
    /// The board, as <port> or <bus>:<address> (see `leaflash info`), when
    /// more than one Rockchip device is attached.
    #[arg(short, long)]
    pub device: Option<String>,
    /// Image file to write.
    #[arg(short, long)]
    pub image: PathBuf,
    /// Size of each rootfs slot (rounded up to a whole MiB). Read from the
    /// card's layout when omitted; needed for a fresh card.
    #[arg(short = 's', long, value_parser = parse_size)]
    pub rootfs_size: Option<u64>,
    /// Reset the board after the image is written.
    #[arg(short = 'r', long, default_value_t = false)]
    pub reset_after_flash: bool,
    /// Mark userdata factory-fresh, so the system formats it on next boot.
    /// Always done when the partition table is rewritten.
    #[arg(short = 'm', long, default_value_t = false)]
    pub userdata_magic: bool,
    /// Slot to write. Defaults to the one the card marks active.
    #[arg(short = 'p', long, value_enum)]
    pub partition: Option<Partition>,
    /// Allow rewriting the partition table (erases the whole card).
    #[arg(long, default_value_t = false)]
    pub allow_partition: bool,
}

/// All inputs to `flash_image`.
#[derive(Debug, Clone)]
pub struct Config {
    pub image: PathBuf,
    pub rootfs_size_bytes: u64,
    pub reset_after_flash: bool,
    pub userdata_magic: bool,
    pub target_partition: Partition,
}

pub fn run(args: FlashArgs) -> Result<()> {
    let mut loader = device::open(args.device.as_deref())?;
    let loader = &mut *loader;
    media::require_capabilities(loader)?;
    let probe = sd::probe(loader)?;
    let existing = probe.table.as_ref().ok().and_then(LayoutInfo::of);

    let rootfs_size_bytes = match args.rootfs_size {
        Some(s) => s,
        None => existing
            .map(|li| li.layout.rootfs_size_bytes())
            .ok_or_else(|| {
                anyhow!(
                    "no LeafKVM partition table on the SD card; \
                     pass --rootfs-size <SIZE> --allow-partition to create one"
                )
            })?,
    };
    let target_partition = match args.partition {
        Some(p) => p,
        None => match existing {
            Some(li) => li.active.ok_or_else(|| {
                anyhow!(
                    "the card has no clear active slot; pass --partition rootfs_a|rootfs_b|both"
                )
            })?,
            None => bail!(
                "no LeafKVM partition table on the SD card; pass --partition rootfs_a|rootfs_b|both"
            ),
        },
    };
    let expected = expected_layout(probe.sectors, rootfs_size_bytes)?;
    let layout_matches = existing.map(|li| li.layout == expected).unwrap_or(false);
    if !layout_matches && !args.allow_partition {
        bail!(
            "this flash would rewrite the SD card's partition table and erase userdata. \
             Pass --allow-partition to proceed."
        );
    }

    let cfg = Config {
        image: args.image,
        rootfs_size_bytes,
        reset_after_flash: args.reset_after_flash,
        userdata_magic: args.userdata_magic,
        target_partition,
    };
    flash_image(loader, &cfg, &crate::report::Cli)?;
    println!(
        "Done.{}",
        if cfg.reset_after_flash {
            " Device reset."
        } else {
            ""
        }
    );
    Ok(())
}

/// The flash workflow, shared by `flash` and the TUI.
pub fn flash_image(loader: &mut dyn Loader, cfg: &Config, report: &dyn Report) -> Result<()> {
    ensure!(cfg.rootfs_size_bytes > 0, "rootfs size must be > 0");
    let img_len = std::fs::metadata(&cfg.image)
        .map_err(|e| anyhow!("cannot read {}: {e}", cfg.image.display()))?
        .len();

    report.stage("Switching storage to the SD card...");
    let total_sectors = media::select(loader, Medium::Sd)?;
    report.stage(&format!(
        "SD card: {} ({total_sectors} sectors)",
        layout::Size(total_sectors * SECTOR_SIZE)
    ));
    let new = layout::Layout::standard(total_sectors, cfg.rootfs_size_bytes)?;
    ensure!(
        img_len <= new.rootfs_a.bytes(),
        "the image is {} but a rootfs slot is {}; pick a larger --rootfs-size",
        layout::Size(img_len),
        layout::Size(new.rootfs_a.bytes())
    );

    let (_, gpt) = sd::read_table(loader, total_sectors)?;
    let existing = gpt.ok().map(|g| layout::CardTable::from_gpt(&g));
    let preserve = existing
        .as_ref()
        .and_then(LayoutInfo::of)
        .is_some_and(|li| li.layout == Layout::of(&new));

    let slots = cfg.target_partition.slots();
    if preserve {
        report.stage(&format!(
            "The partition table matches; refreshing {} only (other partitions left intact).",
            cfg.target_partition
        ));
        for &slot in &slots {
            let span = new.slot(slot);
            media::erase(
                loader,
                span.first,
                span.sectors(),
                media::SD_ERASE_CHUNK,
                slot.name(),
                report,
            )?;
        }
    } else {
        report.stage("Erasing the card and writing a new partition table (userdata is lost)...");
        sd::wipe(loader, cfg.rootfs_size_bytes, report)?;
    }

    for &slot in &slots {
        report.stage(&format!(
            "Writing {} -> {} (sector {})...",
            cfg.image.display(),
            slot,
            new.slot(slot).first
        ));
        sd::write_image(loader, new.slot(slot), &cfg.image, slot.name(), report)?;
    }

    if !preserve {
        // A new table has no active slot until the image is verified.
        let slot = slots[0];
        sd::activate(loader, slot, report)?;
        report.stage(&format!("{slot} marked active."));
    }

    if cfg.userdata_magic && preserve {
        report.stage("Marking userdata factory-fresh (the system formats it on next boot)...");
        media::select(loader, Medium::Sd)?;
        for (lba, sector) in layout::userdata_mark(new.userdata) {
            media::write_verified(loader, lba, &sector, 1, "the userdata mark", report)?;
        }
    }

    if cfg.reset_after_flash {
        report.stage("Resetting the board...");
        loader.reset(ResetTarget::Normal)?;
    }
    Ok(())
}

/// Round a byte count up to a multiple of `granularity_mib` MiB.
pub fn round_up_mib(bytes: u64, granularity_mib: u64) -> u64 {
    let g = granularity_mib * 1024 * 1024;
    if g == 0 {
        return bytes;
    }
    bytes.div_ceil(g) * g
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::Bus;
    use crate::fake::{FakeBus, Mode, Op, SD_SECTORS, World};
    use crate::report::Recorder;

    fn image(len: usize) -> PathBuf {
        let data: Vec<u8> = (0..len).map(|i| (i % 253) as u8).collect();
        let path = std::env::temp_dir().join(format!(
            "leaflash-flash-{}-{}.img",
            std::process::id(),
            fastrand::u32(..)
        ));
        std::fs::write(&path, data).unwrap();
        path
    }

    fn cfg(path: &std::path::Path, p: Partition) -> Config {
        Config {
            image: path.to_path_buf(),
            rootfs_size_bytes: layout::DEFAULT_ROOTFS_SIZE,
            reset_after_flash: false,
            userdata_magic: false,
            target_partition: p,
        }
    }

    #[test]
    fn fresh_card_is_marked_and_activated_after_verify() {
        let bus = FakeBus::new(World::new(Mode::Loader));
        let found = bus.scan().unwrap().remove(0);
        let mut l = bus.open_loader(&found).unwrap();
        let img = image(100_000);
        flash_image(
            &mut *l,
            &cfg(&img, Partition::RootfsB),
            &Recorder::default(),
        )
        .unwrap();
        let w = bus.world.borrow();
        let new = layout::Layout::standard(SD_SECTORS, layout::DEFAULT_ROOTFS_SIZE).unwrap();
        assert!(
            w.sd_sector(new.userdata.first)
                .starts_with(layout::USERDATA_MAGIC)
        );
        // The last write to the slot comes before the table makes it active.
        let ops: Vec<&Op> = w.changes();
        let last_image_write = ops
            .iter()
            .rposition(|op| matches!(op, Op::Write { lba, .. } if *lba >= new.rootfs_b.first && *lba <= new.rootfs_b.last))
            .unwrap();
        let last_table_write = ops
            .iter()
            .rposition(|op| matches!(op, Op::Write { lba, .. } if *lba < 34))
            .unwrap();
        assert!(last_table_write > last_image_write);
        drop(w);
        let p = sd::probe(&mut *l).unwrap();
        assert_eq!(p.table.unwrap().active_slot(), Some(Slot::B));
        std::fs::remove_file(img).ok();
    }

    #[test]
    fn matching_card_is_refreshed_in_place() {
        let bus = FakeBus::new(World::new(Mode::Loader));
        let found = bus.scan().unwrap().remove(0);
        let mut l = bus.open_loader(&found).unwrap();
        let img = image(50_000);
        flash_image(
            &mut *l,
            &cfg(&img, Partition::RootfsA),
            &Recorder::default(),
        )
        .unwrap();
        let new = layout::Layout::standard(SD_SECTORS, layout::DEFAULT_ROOTFS_SIZE).unwrap();
        // userdata now holds data the refresh must not touch.
        bus.world
            .borrow_mut()
            .sd
            .insert(new.userdata.first, vec![0x77; 512]);
        bus.world.borrow_mut().ops.clear();
        flash_image(
            &mut *l,
            &cfg(&img, Partition::RootfsB),
            &Recorder::default(),
        )
        .unwrap();
        let w = bus.world.borrow();
        assert_eq!(w.sd_sector(new.userdata.first), vec![0x77; 512]);
        for op in w.changes() {
            match op {
                Op::Write { lba, .. } | Op::Erase { lba, .. } => {
                    assert!(
                        *lba >= new.rootfs_b.first && *lba <= new.rootfs_b.last,
                        "{op:?}"
                    )
                }
                _ => unreachable!(),
            }
        }
        std::fs::remove_file(img).ok();
    }
}
