//! Where things live on a LeafKVM board: the SPI NOR regions, and the SD
//! card's A/B layout and its rules.
//!
//! The SD card has a protective MBR and a GPT with `rootfs_a`, `rootfs_b`
//! (one size, a multiple of 1 MiB, from LBA 2048) and `userdata` (the
//! rest, at least 16 MiB). The bootloader boots the first partition, in
//! table order, with the legacy-BIOS-bootable attribute (rv1126b-spl-rs
//! `lib/protocols/src/gpt.rs` `find_bootable`); `ota-util` flips that bit
//! between the two slots. `userdata-prepare` formats userdata on boot when
//! it finds the factory-fresh mark at both ends of it.

use std::fmt;

use gptman::{GPT, GPTPartitionEntry};
use thiserror::Error;

use crate::sparse::SparseDisk;

pub const SECTOR: u64 = 512;
pub const MIB: u64 = 1024 * 1024;

/// A run of sectors on a medium.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub lba: u64,
    pub sectors: u64,
}

impl Region {
    pub const fn bytes(&self) -> u64 {
        self.sectors * SECTOR
    }
}

/// The SPI NOR, as `env::LEAFKVM_MTDPARTS` lays it out.
pub mod nor {
    use super::Region;

    pub const ENV: Region = Region {
        lba: 0,
        sectors: 128,
    };
    pub const IDBLOCK: Region = Region {
        lba: 128,
        sectors: 2048,
    };
    /// The bootloader's littlefs options store: from here to the end.
    pub const CONFIG_LBA: u64 = 2176;
    /// Erase unit the loader reports for the NOR: 64 KiB.
    pub const ERASE_SECTORS: u64 = 128;
    /// The smallest NOR the layout fits on: env, idblock and some config.
    pub const MIN_SECTORS: u64 = CONFIG_LBA + 2 * ERASE_SECTORS;

    /// The config region of a NOR of `total` sectors.
    pub fn config(total: u64) -> Region {
        Region {
            lba: CONFIG_LBA,
            sectors: total.saturating_sub(CONFIG_LBA),
        }
    }
}

pub const ROOTFS_A: &str = "rootfs_a";
pub const ROOTFS_B: &str = "rootfs_b";
pub const USERDATA: &str = "userdata";

/// GPT attribute bit 2, "legacy BIOS bootable": the active rootfs.
pub const ATTR_BOOTABLE: u64 = 1 << 2;
/// The first partition starts at 1 MiB, and slot sizes are whole MiB.
pub const FIRST_PART_LBA: u64 = 2048;
pub const DEFAULT_ROOTFS_SIZE: u64 = 512 * MIB;
pub const MIN_USERDATA_SIZE: u64 = 16 * MIB;
/// "Linux filesystem data", 0FC63DAF-8483-4772-8E79-3D69D8477DE4, on-disk order.
pub const LINUX_FS_GUID: [u8; 16] = [
    0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4,
];
/// The factory-fresh mark, as `userdata-prepare` spells it.
pub const USERDATA_MAGIC: &[u8; 20] = b"LEAFKVMUSERDATAMAGIC";

/// Sectors the primary GPT (protective MBR, header, 128 entries) takes at
/// the start of the disk, and the backup (entries, header) at the end.
pub const GPT_PRIMARY_SECTORS: u64 = 34;
pub const GPT_BACKUP_SECTORS: u64 = 33;
/// gptman reads each entry as a whole in-memory struct, a little longer
/// than the 128 bytes on disk, so reading the last primary entry runs into
/// the sector after the table: load that one too.
pub const GPT_PRIMARY_READ_SECTORS: u64 = GPT_PRIMARY_SECTORS + 1;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LayoutError {
    #[error("the rootfs slot size must not be zero")]
    ZeroRootfs,
    #[error(
        "the card ({have}) is too small for two {slot} slots and 16 MiB of userdata (needs {need})"
    )]
    TooSmall { have: Size, slot: Size, need: Size },
    #[error("bad partition table: {0}")]
    Gpt(String),
}

/// A byte count printed in binary units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size(pub u64);

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
        let mut unit = 0;
        let mut v = self.0 as f64;
        while v >= 1024.0 && unit < UNITS.len() - 1 {
            v /= 1024.0;
            unit += 1;
        }
        if unit == 0 || v.fract() == 0.0 {
            write!(f, "{} {}", v as u64, UNITS[unit])
        } else {
            write!(f, "{v:.1} {}", UNITS[unit])
        }
    }
}

/// Parse sizes like "512MiB", "512M" (decimal), "1GiB" or "4096" (bytes).
pub fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num, unit) = s
        .find(|c: char| !c.is_ascii_digit())
        .map(|i| s.split_at(i))
        .unwrap_or((s, ""));
    let n: u64 = num
        .parse()
        .map_err(|_| format!("invalid number: {num:?}"))?;
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1_000,
        "kib" => 1024,
        "m" | "mb" => 1_000_000,
        "mib" => MIB,
        "g" | "gb" => 1_000_000_000,
        "gib" => 1024 * MIB,
        other => return Err(format!("unknown size unit: {other}")),
    };
    n.checked_mul(mult)
        .ok_or_else(|| "size overflow".to_string())
}

/// A partition's sectors, first and last inclusive (GPT's convention).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub first: u64,
    pub last: u64,
}

impl Span {
    pub fn sectors(&self) -> u64 {
        self.last - self.first + 1
    }
    pub fn bytes(&self) -> u64 {
        self.sectors() * SECTOR
    }
}

/// The three LeafKVM partitions of a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub rootfs_a: Span,
    pub rootfs_b: Span,
    pub userdata: Span,
}

impl Layout {
    /// The standard layout for a card of `total` sectors, with `rootfs_size`
    /// bytes per slot (rounded up to a whole MiB).
    pub fn standard(total: u64, rootfs_size: u64) -> Result<Layout, LayoutError> {
        if rootfs_size == 0 {
            return Err(LayoutError::ZeroRootfs);
        }
        let slot = rootfs_size.div_ceil(MIB) * MIB / SECTOR;
        let last_usable = total.saturating_sub(GPT_BACKUP_SECTORS + 1);
        let a = Span {
            first: FIRST_PART_LBA,
            last: FIRST_PART_LBA + slot - 1,
        };
        let b = Span {
            first: a.last + 1,
            last: a.last + slot,
        };
        let u = b.last + 1;
        if last_usable < u || (last_usable - u + 1) * SECTOR < MIN_USERDATA_SIZE {
            return Err(LayoutError::TooSmall {
                have: Size(total * SECTOR),
                slot: Size(slot * SECTOR),
                need: Size(
                    (FIRST_PART_LBA + 2 * slot + GPT_BACKUP_SECTORS) * SECTOR + MIN_USERDATA_SIZE,
                ),
            });
        }
        Ok(Layout {
            rootfs_a: a,
            rootfs_b: b,
            userdata: Span {
                first: u,
                last: last_usable,
            },
        })
    }

    pub fn slot(&self, slot: Slot) -> Span {
        match slot {
            Slot::A => self.rootfs_a,
            Slot::B => self.rootfs_b,
        }
    }
}

/// One of the two rootfs slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    pub fn name(self) -> &'static str {
        match self {
            Slot::A => ROOTFS_A,
            Slot::B => ROOTFS_B,
        }
    }
    pub fn other(self) -> Slot {
        match self {
            Slot::A => Slot::B,
            Slot::B => Slot::A,
        }
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What the bootloader will boot, per the table's bootable bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Active {
    Slot(Slot),
    /// A partition other than the two slots carries the first bootable bit.
    Other(String),
    None,
}

/// A card's partition table as leaflash reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardTable {
    /// Every used entry: (1-based entry number, name, span, bootable).
    pub partitions: Vec<(u32, String, Span, bool)>,
    /// The standard three partitions, when all are there (by name).
    pub layout: Option<Layout>,
    pub active: Active,
}

impl CardTable {
    pub fn from_gpt(gpt: &GPT) -> CardTable {
        let partitions: Vec<_> = gpt
            .iter()
            .filter(|(_, e)| e.is_used())
            .map(|(i, e)| {
                (
                    i,
                    e.partition_name.as_str().to_string(),
                    Span {
                        first: e.starting_lba,
                        last: e.ending_lba,
                    },
                    e.attribute_bits & ATTR_BOOTABLE != 0,
                )
            })
            .collect();
        let span = |name: &str| {
            partitions
                .iter()
                .find(|(_, n, _, _)| n == name)
                .map(|&(_, _, s, _)| s)
        };
        let layout = match (span(ROOTFS_A), span(ROOTFS_B), span(USERDATA)) {
            (Some(a), Some(b), Some(u)) if a.last < b.first && b.last < u.first => Some(Layout {
                rootfs_a: a,
                rootfs_b: b,
                userdata: u,
            }),
            _ => None,
        };
        // The bootloader's rule: the first bootable entry in table order.
        let active = match partitions.iter().find(|p| p.3) {
            None => Active::None,
            Some((_, name, _, _)) if name == ROOTFS_A => Active::Slot(Slot::A),
            Some((_, name, _, _)) if name == ROOTFS_B => Active::Slot(Slot::B),
            Some((_, name, _, _)) => Active::Other(name.clone()),
        };
        CardTable {
            partitions,
            layout,
            active,
        }
    }

    pub fn active_slot(&self) -> Option<Slot> {
        match self.active {
            Active::Slot(s) => Some(s),
            _ => None,
        }
    }

    /// Whether the slots have the same size (all leaflash layouts do).
    pub fn slots_match(&self) -> bool {
        self.layout
            .is_some_and(|l| l.rootfs_a.sectors() == l.rootfs_b.sectors())
    }
}

fn random_guid() -> [u8; 16] {
    let mut g = [0u8; 16];
    for b in &mut g {
        *b = fastrand::u8(..);
    }
    // RFC 4122 version 4, variant 1, in GPT's mixed-endian order.
    g[7] = (g[7] & 0x0F) | 0x40;
    g[8] = (g[8] & 0x3F) | 0x80;
    g
}

/// A new table for `layout` on a disk of `disk.sectors()` sectors, with no
/// slot active (activation comes after the rootfs is verified).
pub fn new_gpt(disk: &mut SparseDisk, layout: &Layout) -> Result<GPT, LayoutError> {
    let mut gpt =
        GPT::new_from(disk, SECTOR, random_guid()).map_err(|e| LayoutError::Gpt(e.to_string()))?;
    gpt.align = FIRST_PART_LBA;
    for (i, (name, span)) in [
        (ROOTFS_A, layout.rootfs_a),
        (ROOTFS_B, layout.rootfs_b),
        (USERDATA, layout.userdata),
    ]
    .into_iter()
    .enumerate()
    {
        gpt[i as u32 + 1] = GPTPartitionEntry {
            partition_type_guid: LINUX_FS_GUID,
            unique_partition_guid: random_guid(),
            starting_lba: span.first,
            ending_lba: span.last,
            attribute_bits: 0,
            partition_name: name.into(),
        };
    }
    if gpt.header.last_usable_lba != layout.userdata.last {
        return Err(LayoutError::Gpt(format!(
            "the table ends at sector {}, the layout at {}",
            gpt.header.last_usable_lba, layout.userdata.last
        )));
    }
    Ok(gpt)
}

/// Make `slot` the only bootable partition.
pub fn set_active(gpt: &mut GPT, slot: Slot) -> Result<(), LayoutError> {
    let mut found = false;
    for (_, e) in gpt.iter_mut() {
        if !e.is_used() {
            continue;
        }
        if e.partition_name.as_str() == slot.name() && !found {
            e.attribute_bits |= ATTR_BOOTABLE;
            found = true;
        } else {
            e.attribute_bits &= !ATTR_BOOTABLE;
        }
    }
    if found {
        Ok(())
    } else {
        Err(LayoutError::Gpt(format!("no {slot} partition")))
    }
}

/// The sectors that mark `userdata` factory-fresh: the magic at the very
/// start of its first sector and at the very end of its last, zeros
/// elsewhere in both.
pub fn userdata_mark(userdata: Span) -> Vec<(u64, Vec<u8>)> {
    let m = USERDATA_MAGIC.len();
    let mut head = vec![0u8; SECTOR as usize];
    head[..m].copy_from_slice(USERDATA_MAGIC);
    if userdata.first == userdata.last {
        head[SECTOR as usize - m..].copy_from_slice(USERDATA_MAGIC);
        return vec![(userdata.first, head)];
    }
    let mut tail = vec![0u8; SECTOR as usize];
    tail[SECTOR as usize - m..].copy_from_slice(USERDATA_MAGIC);
    vec![(userdata.first, head), (userdata.last, tail)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    /// 3.8 GiB card of the factory reference board.
    const NUCBOX2: u64 = 7_864_320;
    /// 59.5 GiB card of unit 6f25.
    const UNIT_6F25: u64 = 124_735_488;

    #[test]
    fn standard_layout() {
        for total in [NUCBOX2, UNIT_6F25] {
            let l = Layout::standard(total, DEFAULT_ROOTFS_SIZE).unwrap();
            assert_eq!(
                l.rootfs_a,
                Span {
                    first: 2048,
                    last: 2048 + 1_048_576 - 1
                }
            );
            assert_eq!(l.rootfs_b.first, 2048 + 1_048_576);
            assert_eq!(l.rootfs_b.sectors(), 1_048_576);
            assert_eq!(l.userdata.first, 2048 + 2 * 1_048_576);
            assert_eq!(l.userdata.last, total - 34);
        }
    }

    #[test]
    fn rounding_and_limits() {
        let l = Layout::standard(NUCBOX2, 300 * 1000 * 1000).unwrap();
        assert_eq!(l.rootfs_a.bytes() % MIB, 0);
        assert!(l.rootfs_a.bytes() >= 300 * 1000 * 1000);
        assert!(l.rootfs_a.bytes() - 300 * 1000 * 1000 < MIB);
        assert_eq!(Layout::standard(NUCBOX2, 0), Err(LayoutError::ZeroRootfs));
        // Exactly 16 MiB of userdata fits; one sector less does not.
        let total = 2048 + 2 * 1_048_576 + 32768 + 33;
        assert_eq!(
            Layout::standard(total, DEFAULT_ROOTFS_SIZE)
                .unwrap()
                .userdata
                .bytes(),
            MIN_USERDATA_SIZE
        );
        assert!(matches!(
            Layout::standard(total - 1, DEFAULT_ROOTFS_SIZE),
            Err(LayoutError::TooSmall { .. })
        ));
        assert!(Layout::standard(1000, DEFAULT_ROOTFS_SIZE).is_err());
    }

    fn write_table(total: u64, layout: &Layout, active: Option<Slot>) -> SparseDisk {
        let mut disk = SparseDisk::new(total);
        disk.load_zeroed(0, GPT_PRIMARY_READ_SECTORS);
        disk.load_zeroed(total - GPT_BACKUP_SECTORS, GPT_BACKUP_SECTORS);
        let mut gpt = new_gpt(&mut disk, layout).unwrap();
        if let Some(slot) = active {
            set_active(&mut gpt, slot).unwrap();
        }
        GPT::write_protective_mbr_into(&mut disk, SECTOR).unwrap();
        gpt.write_into(&mut disk).unwrap();
        disk
    }

    #[test]
    fn table_round_trip() {
        let layout = Layout::standard(NUCBOX2, DEFAULT_ROOTFS_SIZE).unwrap();
        let mut disk = write_table(NUCBOX2, &layout, Some(Slot::B));
        // Writes land only in the two GPT areas.
        let dirty: Vec<_> = disk
            .dirty()
            .iter()
            .map(|(l, b)| (*l, b.len() as u64 / SECTOR))
            .collect();
        assert_eq!(dirty, vec![(0, 34), (NUCBOX2 - 33, 33)]);
        let gpt = GPT::read_from(&mut disk, SECTOR).unwrap();
        let table = CardTable::from_gpt(&gpt);
        assert_eq!(table.layout, Some(layout));
        assert_eq!(table.active, Active::Slot(Slot::B));
        assert!(table.slots_match());
        assert_eq!(
            table
                .partitions
                .iter()
                .map(|p| p.1.as_str())
                .collect::<Vec<_>>(),
            [ROOTFS_A, ROOTFS_B, USERDATA]
        );
        // The header matches what lkdev writes.
        let h = &gpt.header;
        assert_eq!((h.primary_lba, h.backup_lba), (1, NUCBOX2 - 1));
        assert_eq!((h.first_usable_lba, h.last_usable_lba), (34, NUCBOX2 - 34));
        assert_eq!(
            (
                h.partition_entry_lba,
                h.number_of_partition_entries,
                h.size_of_partition_entry
            ),
            (2, 128, 128)
        );
        // Protective MBR.
        let mbr = disk.sector(0).unwrap();
        assert_eq!(&mbr[510..], &[0x55, 0xaa]);
        assert_eq!(mbr[450], 0xEE);
    }

    #[test]
    fn backup_table_is_used_when_the_primary_is_gone() {
        let layout = Layout::standard(NUCBOX2, DEFAULT_ROOTFS_SIZE).unwrap();
        let mut disk = write_table(NUCBOX2, &layout, Some(Slot::A));
        disk.seek(SeekFrom::Start(SECTOR)).unwrap();
        disk.write_all(&[0u8; 512]).unwrap();
        let gpt = GPT::read_from(&mut disk, SECTOR).unwrap();
        assert_eq!(CardTable::from_gpt(&gpt).active, Active::Slot(Slot::A));
    }

    #[test]
    fn active_follows_the_bootloader_rule() {
        let layout = Layout::standard(NUCBOX2, DEFAULT_ROOTFS_SIZE).unwrap();
        let mut disk = write_table(NUCBOX2, &layout, None);
        let mut gpt = GPT::read_from(&mut disk, SECTOR).unwrap();
        assert_eq!(CardTable::from_gpt(&gpt).active, Active::None);
        // Both bootable: the first in table order wins.
        gpt[1].attribute_bits |= ATTR_BOOTABLE;
        gpt[2].attribute_bits |= ATTR_BOOTABLE;
        assert_eq!(CardTable::from_gpt(&gpt).active, Active::Slot(Slot::A));
        set_active(&mut gpt, Slot::B).unwrap();
        assert_eq!(gpt[1].attribute_bits & ATTR_BOOTABLE, 0);
        assert_eq!(CardTable::from_gpt(&gpt).active, Active::Slot(Slot::B));
        gpt[3].attribute_bits |= ATTR_BOOTABLE;
        gpt[2].attribute_bits = 0;
        assert_eq!(
            CardTable::from_gpt(&gpt).active,
            Active::Other(USERDATA.into())
        );
    }

    #[test]
    fn foreign_tables_have_no_layout() {
        let layout = Layout::standard(NUCBOX2, DEFAULT_ROOTFS_SIZE).unwrap();
        let mut disk = write_table(NUCBOX2, &layout, None);
        let mut gpt = GPT::read_from(&mut disk, SECTOR).unwrap();
        gpt[3].partition_name = "data".into();
        assert_eq!(CardTable::from_gpt(&gpt).layout, None);
    }

    #[test]
    fn userdata_marks() {
        let marks = userdata_mark(Span {
            first: 100,
            last: 200,
        });
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].0, 100);
        assert!(marks[0].1.starts_with(USERDATA_MAGIC));
        assert!(marks[0].1[20..].iter().all(|&b| b == 0));
        assert_eq!(marks[1].0, 200);
        assert!(marks[1].1.ends_with(USERDATA_MAGIC));
        assert!(marks[1].1[..492].iter().all(|&b| b == 0));
        let one = userdata_mark(Span { first: 5, last: 5 });
        assert_eq!(one.len(), 1);
        assert!(one[0].1.starts_with(USERDATA_MAGIC) && one[0].1.ends_with(USERDATA_MAGIC));
    }

    #[test]
    fn parse_sizes() {
        assert_eq!(parse_size("512MiB"), Ok(512 * MIB));
        assert_eq!(parse_size("1GiB"), Ok(1024 * MIB));
        assert_eq!(parse_size("300M"), Ok(300_000_000));
        assert_eq!(parse_size(" 4096 "), Ok(4096));
        assert!(parse_size("12XB").is_err());
        assert!(parse_size("MiB").is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(Size(512 * MIB).to_string(), "512 MiB");
        assert_eq!(Size(1536).to_string(), "1.5 KiB");
        assert_eq!(Size(100).to_string(), "100 B");
        assert_eq!(Size(124_735_488 * 512).to_string(), "59.5 GiB");
    }
}
