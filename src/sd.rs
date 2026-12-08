//! The SD card: its partition table, the rootfs slots and userdata.

use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use gptman::GPT;

use crate::board::{Loader, Medium};
use crate::fsinfo::{self, FsInfo};
use crate::layout::{
    self, CardTable, GPT_BACKUP_SECTORS, GPT_PRIMARY_READ_SECTORS, Layout, SECTOR, Size, Slot, Span,
};
use crate::media::{self, SD_CHUNK, SD_ERASE_CHUNK};
use crate::report::Report;
use crate::sparse::SparseDisk;

/// What is on the card now.
#[derive(Debug, Clone)]
pub struct SdProbe {
    pub sectors: u64,
    pub table: Result<CardTable, String>,
    /// The filesystem in each slot, when the standard layout is there.
    pub slots: Vec<(Slot, Option<FsInfo>)>,
}

impl SdProbe {
    pub fn describe(&self) -> String {
        let mut s = format!("SD card {}", Size(self.sectors * SECTOR));
        match &self.table {
            Err(e) => s += &format!(": no partition table ({e})"),
            Ok(t) => {
                if t.layout.is_none() {
                    s += ": not a LeafKVM layout";
                }
                for (n, name, span, boot) in &t.partitions {
                    s += &format!(
                        "\n  {n}: {name:<10} {:>10} at sector {}{}",
                        Size(span.bytes()).to_string(),
                        span.first,
                        if *boot { "  [bootable]" } else { "" }
                    );
                    if let Some((_, fs)) = self.slots.iter().find(|(slot, _)| slot.name() == name) {
                        match fs {
                            Some(fs) => s += &format!("  {} {:?}", fs.fs, fs.label),
                            None => s += "  (no filesystem)",
                        }
                    }
                }
                s += &format!(
                    "\n  active: {}",
                    match &t.active {
                        layout::Active::Slot(slot) => slot.to_string(),
                        layout::Active::Other(name) => format!("{name} (not a rootfs slot)"),
                        layout::Active::None => "none".to_string(),
                    }
                );
            }
        }
        s
    }
}

/// Read the two GPT areas of a card of `sectors` sectors into a sparse
/// image, and parse the table from it (primary, else backup).
pub fn read_table(
    loader: &mut dyn Loader,
    sectors: u64,
) -> Result<(SparseDisk, Result<GPT, String>)> {
    if sectors < GPT_PRIMARY_READ_SECTORS + GPT_BACKUP_SECTORS {
        bail!("the card is only {sectors} sectors");
    }
    let mut disk = SparseDisk::new(sectors);
    let primary = media::read(loader, 0, GPT_PRIMARY_READ_SECTORS, SD_CHUNK)
        .context("reading the primary partition table")?;
    disk.load(0, &primary);
    let backup_lba = sectors - GPT_BACKUP_SECTORS;
    let backup = media::read(loader, backup_lba, GPT_BACKUP_SECTORS, SD_CHUNK)
        .context("reading the backup partition table")?;
    disk.load(backup_lba, &backup);
    let gpt = GPT::read_from(&mut disk, SECTOR).map_err(|e| e.to_string());
    Ok((disk, gpt))
}

/// The filesystem at the start of `span`, if any.
pub fn read_fs(loader: &mut dyn Loader, span: Span) -> Result<Option<FsInfo>> {
    let head = media::read(
        loader,
        span.first,
        fsinfo::HEAD_LEN as u64 / SECTOR,
        SD_CHUNK,
    )?;
    Ok(fsinfo::inspect(&head))
}

/// Select the card and read what is on it (read-only).
pub fn probe(loader: &mut dyn Loader) -> Result<SdProbe> {
    let sectors = media::select(loader, Medium::Sd)?;
    let (_, gpt) = read_table(loader, sectors)?;
    let table = gpt.map(|g| CardTable::from_gpt(&g));
    let mut slots = Vec::new();
    if let Ok(CardTable {
        layout: Some(l), ..
    }) = &table
    {
        for slot in [Slot::A, Slot::B] {
            slots.push((slot, read_fs(loader, l.slot(slot))?));
        }
    }
    Ok(SdProbe {
        sectors,
        table,
        slots,
    })
}

/// Write what changed in `disk` back to the card and read it back.
fn flush(
    loader: &mut dyn Loader,
    disk: &mut SparseDisk,
    what: &str,
    report: &dyn Report,
) -> Result<()> {
    crate::interrupt::critical(|| {
        for (lba, bytes) in disk.dirty() {
            media::write_verified(loader, lba, &bytes, SD_CHUNK, what, report)?;
        }
        disk.clear_dirty();
        Ok(())
    })
}

/// Erase the whole card and give it the standard layout, no slot active,
/// userdata marked factory-fresh. Everything is read back.
pub fn wipe(loader: &mut dyn Loader, rootfs_size: u64, report: &dyn Report) -> Result<Layout> {
    let sectors = media::select(loader, Medium::Sd)?;
    let layout = Layout::standard(sectors, rootfs_size)?;
    media::erase(loader, 0, sectors, SD_ERASE_CHUNK, "the SD card", report)?;

    let mut disk = SparseDisk::new(sectors);
    disk.load_zeroed(0, GPT_PRIMARY_READ_SECTORS);
    disk.load_zeroed(sectors - GPT_BACKUP_SECTORS, GPT_BACKUP_SECTORS);
    let mut gpt = layout::new_gpt(&mut disk, &layout)?;
    GPT::write_protective_mbr_into(&mut disk, SECTOR).map_err(|e| anyhow!("{e}"))?;
    gpt.write_into(&mut disk).map_err(|e| anyhow!("{e}"))?;
    flush(loader, &mut disk, "the partition table", report)?;

    let (_, back) = read_table(loader, sectors)?;
    let back =
        CardTable::from_gpt(&back.map_err(|e| anyhow!("the new table does not read back: {e}"))?);
    if back.layout != Some(layout) {
        bail!("the new partition table read back different: {back:?}");
    }

    for (lba, sector) in layout::userdata_mark(layout.userdata) {
        media::write_verified(loader, lba, &sector, 1, "the userdata mark", report)?;
    }
    report.stage(&format!(
        "  partitioned: rootfs_a and rootfs_b {} each, userdata {} (marked factory-fresh)",
        Size(layout.rootfs_a.bytes()),
        Size(layout.userdata.bytes())
    ));
    Ok(layout)
}

/// Write the image at `path` into `span` and read it back.
pub fn write_image(
    loader: &mut dyn Loader,
    span: Span,
    path: &Path,
    what: &str,
    report: &dyn Report,
) -> Result<()> {
    let size = std::fs::metadata(path)
        .with_context(|| format!("reading {}", path.display()))?
        .len();
    if size == 0 {
        bail!("{} is empty", path.display());
    }
    if size > span.bytes() {
        bail!(
            "{} ({}) does not fit in {what} ({})",
            path.display(),
            Size(size),
            Size(span.bytes())
        );
    }
    media::select(loader, Medium::Sd)?;
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    media::write_stream(loader, span.first, &mut file, size, SD_CHUNK, what, report)?;
    let mut file = File::open(path)?;
    media::verify_stream(loader, span.first, &mut file, size, SD_CHUNK, what, report)
}

/// Make `slot` the one the bootloader boots, and read the table back.
/// Returns the slot's unique partition GUID (as Linux prints PARTUUIDs).
pub fn activate(loader: &mut dyn Loader, slot: Slot, report: &dyn Report) -> Result<String> {
    let sectors = media::select(loader, Medium::Sd)?;
    let (mut disk, gpt) = read_table(loader, sectors)?;
    let mut gpt = gpt.map_err(|e| anyhow!("the card has no readable partition table: {e}"))?;
    layout::set_active(&mut gpt, slot)?;
    gpt.write_into(&mut disk).map_err(|e| anyhow!("{e}"))?;
    flush(loader, &mut disk, "the partition table", report)?;
    let (_, back) = read_table(loader, sectors)?;
    let back = back.map_err(|e| anyhow!("the table does not read back: {e}"))?;
    let table = CardTable::from_gpt(&back);
    if table.active_slot() != Some(slot) {
        bail!(
            "{slot} did not read back as the active slot ({:?})",
            table.active
        );
    }
    let (_, entry) = back
        .iter()
        .find(|(_, e)| e.is_used() && e.partition_name.as_str() == slot.name())
        .ok_or_else(|| anyhow!("no {slot} entry"))?;
    Ok(partuuid(&entry.unique_partition_guid))
}

/// A GPT GUID (on-disk byte order) as Linux prints it.
pub fn partuuid(g: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g[3],
        g[2],
        g[1],
        g[0],
        g[5],
        g[4],
        g[7],
        g[6],
        g[8],
        g[9],
        g[10],
        g[11],
        g[12],
        g[13],
        g[14],
        g[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::Bus;
    use crate::fake::{FakeBus, Mode, Op, SD_SECTORS, World};
    use crate::report::Recorder;

    fn loader(world: World) -> (FakeBus, Box<dyn Loader>) {
        let bus = FakeBus::new(world);
        let found = bus.scan().unwrap().remove(0);
        let l = bus.open_loader(&found).unwrap();
        (bus, l)
    }

    fn image(name: &str, label: &str, len: usize) -> std::path::PathBuf {
        let mut data = crate::fsinfo::tests::erofs_head(label);
        data.resize(len, 0);
        for (i, b) in data.iter_mut().enumerate().skip(4096) {
            *b = (i % 251) as u8;
        }
        let path = std::env::temp_dir().join(format!(
            "leaflash-{name}-{}-{}.img",
            std::process::id(),
            fastrand::u32(..)
        ));
        std::fs::write(&path, data).unwrap();
        path
    }

    #[test]
    fn wipe_then_flash_then_activate() {
        let (bus, mut l) = loader(World::new(Mode::Loader));
        let r = Recorder::default();
        let layout = wipe(&mut *l, layout::DEFAULT_ROOTFS_SIZE, &r).unwrap();
        let p = probe(&mut *l).unwrap();
        let t = p.table.clone().unwrap();
        assert_eq!(t.layout, Some(layout));
        assert_eq!(t.active, layout::Active::None);
        // The userdata mark is in place.
        let w = bus.world.borrow();
        assert!(
            w.sd_sector(layout.userdata.first)
                .starts_with(layout::USERDATA_MAGIC)
        );
        assert!(
            w.sd_sector(layout.userdata.last)
                .ends_with(layout::USERDATA_MAGIC)
        );
        drop(w);

        let img = image("wipe", "lks-0002-0037se", 3 * 1024 * 1024 + 100);
        write_image(&mut *l, layout.rootfs_a, &img, "rootfs_a", &r).unwrap();
        let uuid = activate(&mut *l, Slot::A, &r).unwrap();
        assert_eq!(uuid.len(), 36);
        let p = probe(&mut *l).unwrap();
        assert_eq!(p.table.unwrap().active, layout::Active::Slot(Slot::A));
        assert_eq!(p.slots[0].1.as_ref().unwrap().label, "lks-0002-0037se");
        assert_eq!(p.slots[1].1, None);
        let data = std::fs::read(&img).unwrap();
        let w = bus.world.borrow();
        assert_eq!(w.sd_bytes(layout.rootfs_a.first, data.len()), data);
        // The partial last sector was padded with zeros.
        let end = layout.rootfs_a.first + data.len() as u64 / SECTOR;
        assert!(w.sd_sector(end)[data.len() % 512..].iter().all(|&b| b == 0));
        std::fs::remove_file(img).ok();
    }

    #[test]
    fn verify_catches_a_bad_sector() {
        let mut world = World::new(Mode::Loader);
        let layout = Layout::standard(SD_SECTORS, layout::DEFAULT_ROOTFS_SIZE).unwrap();
        world.faults.flip_on_read = Some(layout.rootfs_b.first + 5);
        let (_bus, mut l) = loader(world);
        let img = image("flip", "lks-0002-0037se", 64 * 1024);
        let err = write_image(
            &mut *l,
            layout.rootfs_b,
            &img,
            "rootfs_b",
            &Recorder::default(),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("1 bad sectors"), "{err:#}");
        std::fs::remove_file(img).ok();
    }

    #[test]
    fn image_too_big_is_refused_before_writing() {
        let (bus, mut l) = loader(World::new(Mode::Loader));
        let img = image("big", "x", 2 * 1024 * 1024);
        let span = Span {
            first: 2048,
            last: 2048 + 2047,
        };
        assert!(write_image(&mut *l, span, &img, "rootfs_a", &Recorder::default()).is_err());
        assert!(bus.world.borrow().changes().is_empty());
        std::fs::remove_file(img).ok();
    }

    #[test]
    fn activation_writes_only_the_tables() {
        let (bus, mut l) = loader(World::new(Mode::Loader));
        let r = Recorder::default();
        wipe(&mut *l, layout::DEFAULT_ROOTFS_SIZE, &r).unwrap();
        bus.world.borrow_mut().ops.clear();
        activate(&mut *l, Slot::B, &r).unwrap();
        let w = bus.world.borrow();
        for op in w.changes() {
            match op {
                Op::Write { lba, count, .. } => {
                    assert!(*lba + count <= 34 || *lba >= SD_SECTORS - 33, "{op:?}")
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn no_card() {
        let mut world = World::new(Mode::Loader);
        world.faults.no_sd = true;
        let (_bus, mut l) = loader(world);
        let err = probe(&mut *l).unwrap_err();
        assert!(format!("{err:#}").contains("SD card inserted"), "{err:#}");
    }

    #[test]
    fn partuuids() {
        let g = [
            0xb0, 0x31, 0x0e, 0x09, 0x0e, 0x34, 0xb6, 0x45, 0x8d, 0x0d, 0xb0, 0xf0, 0x8b, 0x6e,
            0xc0, 0x72,
        ];
        assert_eq!(partuuid(&g), "090e31b0-340e-45b6-8d0d-b0f08b6ec072");
    }
}
