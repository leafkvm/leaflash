//! The bootloader image: a plain `RKNS` idblock (rv1126b-spl-rs
//! `idblock/IDBLOCK_FORMAT.md`).
//!
//! The same file is used twice. Written to the SPI NOR at 64 KiB, it is what
//! the mask ROM boots. Cut into "areas", it is what the mask ROM's USB
//! download takes: the header and every component but the last as 0x471
//! areas (the DDR init), the last component as the 0x472 area (the
//! bootloader, which then starts in loader mode).

use sha2::{Digest, Sha256};
use thiserror::Error;

pub const SECTOR: usize = 512;
/// The `idblock` NOR partition holds at most this much.
pub const MAX_SIZE: usize = 1024 * 1024;

/// RV1126B mask ROM load windows: SRAM, and DRAM once the DDR init has run.
const SRAM: (u64, u64) = (0x3FFB_1000, 0x3FFC_0000);
const DRAM: (u64, u64) = (0x4000_0000, 0x5000_0000);
/// Load address "wherever the ROM puts it".
const LOAD_AUTO: u32 = 0xFFFF_FFFF;

const COMPONENTS_AT: usize = 0x78;
const COMPONENT_STRIDE: usize = 0x58;
/// Header flags: low nibble = hash algorithm (1 = SHA-256), this bit = no hashes.
const FLAG_NO_VERIFY: u16 = 0x4000;

/// Mask ROM USB download area numbers.
pub const AREA_471: u16 = 0x471;
pub const AREA_472: u16 = 0x472;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IdblockError {
    #[error("{0} bytes is not a whole number of sectors between 512 bytes and 1 MiB")]
    Size(usize),
    #[error("not an unsigned RKNS idblock (magic {0:02x?}); signed RKSS images are not supported")]
    Magic([u8; 4]),
    #[error("component count {0} (must be 1 to 4)")]
    Count(u32),
    #[error("the header carries no SHA-256 hashes (flags {0:#06x})")]
    NoHashes(u16),
    #[error("component {0} is empty, overlaps the header or runs past the end of the image")]
    Range(usize),
    #[error("component {0} overlaps another")]
    Overlap(usize),
    #[error("component {0} fails its SHA-256")]
    Hash(usize),
    #[error("component {index} loads at {load:#010x}, outside the RV1126B mask ROM windows")]
    Load { index: usize, load: u64 },
    #[error("a mask ROM download needs at least two components (DDR init and bootloader)")]
    TooFewForDownload,
}

/// One component of an idblock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub index: usize,
    /// Byte range in the image.
    pub start: usize,
    pub end: usize,
    pub load: u64,
}

/// A checked RKNS idblock.
#[derive(Debug, Clone)]
pub struct Idblock {
    data: Vec<u8>,
    components: Vec<Component>,
}

/// One mask ROM download: the area number, the bytes and what they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Area<'a> {
    pub area: u16,
    pub data: &'a [u8],
    pub label: String,
}

impl Idblock {
    /// Check `data` the way the mask ROM would before running it.
    pub fn parse(data: Vec<u8>) -> Result<Idblock, IdblockError> {
        let len = data.len();
        if !(SECTOR..=MAX_SIZE).contains(&len) || !len.is_multiple_of(SECTOR) {
            return Err(IdblockError::Size(len));
        }
        if &data[..4] != b"RKNS" {
            return Err(IdblockError::Magic(data[..4].try_into().unwrap()));
        }
        let u16_at = |at: usize| u16::from_le_bytes([data[at], data[at + 1]]);
        let u32_at = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());

        let count = (u32_at(0x08) >> 16) & 0xF;
        if !(1..=4).contains(&count) {
            return Err(IdblockError::Count(count));
        }
        let flags = u16_at(0x0C);
        if flags & FLAG_NO_VERIFY != 0 || flags & 0xF != 1 {
            return Err(IdblockError::NoHashes(flags));
        }

        let mut components: Vec<Component> = Vec::new();
        for index in 0..count as usize {
            let at = COMPONENTS_AT + index * COMPONENT_STRIDE;
            let start = usize::from(u16_at(at)) * SECTOR;
            let size = usize::from(u16_at(at + 2)) * SECTOR;
            let end = start + size;
            if start == 0 || size == 0 || end > len {
                return Err(IdblockError::Range(index));
            }
            if components.iter().any(|c| start < c.end && c.start < end) {
                return Err(IdblockError::Overlap(index));
            }
            if Sha256::digest(&data[start..end])[..] != data[at + 0x18..at + 0x38] {
                return Err(IdblockError::Hash(index));
            }
            let load = match u32_at(at + 4) {
                LOAD_AUTO if index == 0 => SRAM.0,
                LOAD_AUTO => DRAM.0,
                load => u64::from(load),
            };
            let top = load + size as u64;
            let fits = |(lo, hi): (u64, u64)| lo <= load && top <= hi;
            if !fits(SRAM) && !fits(DRAM) {
                return Err(IdblockError::Load { index, load });
            }
            components.push(Component {
                index,
                start,
                end,
                load,
            });
        }
        // The header is everything before the first component.
        let header_end = components.iter().map(|c| c.start).min().unwrap();
        if header_end < COMPONENTS_AT + count as usize * COMPONENT_STRIDE {
            return Err(IdblockError::Range(0));
        }
        Ok(Idblock { data, components })
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    #[cfg(test)]
    pub fn components(&self) -> &[Component] {
        &self.components
    }

    pub fn sha256(&self) -> String {
        hex::encode(Sha256::digest(&self.data))
    }

    /// What the mask ROM's USB download takes, in order: the header and
    /// every component but the last to 0x471, the last component to 0x472.
    pub fn maskrom_areas(&self) -> Result<Vec<Area<'_>>, IdblockError> {
        if self.components.len() < 2 {
            return Err(IdblockError::TooFewForDownload);
        }
        let first = self.components.iter().map(|c| c.start).min().unwrap();
        let mut areas = vec![Area {
            area: AREA_471,
            data: &self.data[..first],
            label: "header".into(),
        }];
        let (last, rest) = self.components.split_last().unwrap();
        for c in rest {
            areas.push(Area {
                area: AREA_471,
                data: &self.data[c.start..c.end],
                label: format!("component {}", c.index),
            });
        }
        areas.push(Area {
            area: AREA_472,
            data: &self.data[last.start..last.end],
            label: format!("component {}", last.index),
        });
        Ok(areas)
    }

    /// One line per component, for logs.
    pub fn describe(&self) -> String {
        let mut out = format!(
            "RKNS idblock, {} bytes, {} components, sha256 {}",
            self.data.len(),
            self.components.len(),
            &self.sha256()[..16]
        );
        for c in &self.components {
            out += &format!(
                "\n  component {}: {} bytes at {:#x}, loads at {:#010x}",
                c.index,
                c.end - c.start,
                c.start,
                c.load
            );
        }
        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A valid two-component image: header sector, then one sector each.
    pub(crate) fn synthetic() -> Vec<u8> {
        let mut image = vec![0; 3 * SECTOR];
        image[..4].copy_from_slice(b"RKNS");
        image[8..12].copy_from_slice(&(2u32 << 16).to_le_bytes());
        image[12] = 1;
        for i in 0..2 {
            let at = COMPONENTS_AT + i * COMPONENT_STRIDE;
            image[at..at + 2].copy_from_slice(&((i + 1) as u16).to_le_bytes());
            image[at + 2] = 1;
            image[at + 4..at + 8].copy_from_slice(&LOAD_AUTO.to_le_bytes());
            let start = (i + 1) * SECTOR;
            for (k, b) in image[start..start + SECTOR].iter_mut().enumerate() {
                *b = (k * 7 + i) as u8;
            }
            let hash = Sha256::digest(&image[start..start + SECTOR]);
            image[at + 0x18..at + 0x38].copy_from_slice(&hash);
        }
        image
    }

    #[test]
    fn accepts_valid() {
        let id = Idblock::parse(synthetic()).unwrap();
        assert_eq!(id.components().len(), 2);
        assert_eq!(id.components()[0].load, SRAM.0);
        assert_eq!(id.components()[1].load, DRAM.0);
        let areas = id.maskrom_areas().unwrap();
        let shape: Vec<_> = areas.iter().map(|a| (a.area, a.data.len())).collect();
        assert_eq!(shape, vec![(0x471, 512), (0x471, 512), (0x472, 512)]);
        assert_eq!(areas[1].data, &id.data()[512..1024]);
        assert_eq!(areas[2].data, &id.data()[1024..1536]);
    }

    #[test]
    fn rejects_corruption() {
        let image = synthetic();
        // Each (offset, value) breaks one rule.
        for (at, value) in [
            (0, 0),       // magic
            (10, 0),      // no components
            (10, 5),      // too many components
            (12, 3),      // not SHA-256
            (13, 0x40),   // hashes off
            (0x78, 0),    // component 0 at sector 0
            (0x7a, 0),    // component 0 empty
            (0x78, 4),    // component 0 past the end
            (0xd0, 1),    // component 1 overlaps component 0
            (0x7c, 0),    // component 0 load address outside the windows
            (512, 1),     // component 0 hash
            (1100, 0xff), // component 1 hash
        ] {
            let mut bad = image.clone();
            bad[at] = value;
            assert!(
                Idblock::parse(bad).is_err(),
                "accepted corruption at {at:#x}"
            );
        }
        for len in [0, 511, 513, 1024] {
            assert!(Idblock::parse(image[..len].to_vec()).is_err(), "len {len}");
        }
        assert!(matches!(
            Idblock::parse(vec![0; MAX_SIZE + SECTOR]),
            Err(IdblockError::Size(_))
        ));
    }

    #[test]
    fn one_component_cannot_be_downloaded() {
        let mut image = synthetic();
        image[8..12].copy_from_slice(&(1u32 << 16).to_le_bytes());
        let id = Idblock::parse(image).unwrap();
        assert_eq!(id.maskrom_areas(), Err(IdblockError::TooFewForDownload));
    }

    /// A real build (rv1126b-spl-rs `build/leafkvm-idblock.img`), when
    /// `LEAFLASH_IDBLOCK` names one.
    #[test]
    fn real_idblock() {
        let Ok(path) = std::env::var("LEAFLASH_IDBLOCK") else {
            return;
        };
        let id = Idblock::parse(std::fs::read(path).unwrap()).unwrap();
        let areas = id.maskrom_areas().unwrap();
        assert_eq!(areas.len(), 3);
        assert_eq!(areas[0].data.len(), id.components()[0].start);
        assert_eq!(
            areas.iter().map(|a| a.area).collect::<Vec<_>>(),
            [0x471, 0x471, 0x472]
        );
    }
}
