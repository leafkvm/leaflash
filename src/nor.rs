//! The SPI NOR: the env and the idblock the mask ROM boots, and the
//! bootloader's `config` region.

use anyhow::{Context, Result, bail};

use crate::board::{Loader, Medium};
use crate::env::{self, EnvError};
use crate::idblock::Idblock;
use crate::layout::{Region, SECTOR, Size, nor};
use crate::media::{self, NOR_CHUNK};
use crate::report::Report;

/// What is on the NOR now.
#[derive(Debug, Clone)]
pub struct NorProbe {
    pub sectors: u64,
    /// The env's mtdparts value, or why there is none.
    pub mtdparts: Result<String, EnvError>,
    /// The first bytes of the idblock partition (`RKNS` when there is one).
    pub idblock_magic: [u8; 4],
}

impl NorProbe {
    /// Whether the config region must be erased before the new bootloader
    /// runs: it formats its littlefs there only if the region is all 0xFF,
    /// which it is not on a NOR laid out by something else (the old U-Boot
    /// layout puts U-Boot and its resources there). A NOR already laid out
    /// as LeafKVM's keeps its options.
    pub fn config_needs_erase(&self) -> bool {
        let capacity = self.sectors * SECTOR;
        let want = env::parse_mtdparts(env::LEAFKVM_MTDPARTS, capacity);
        match &self.mtdparts {
            Ok(value) => env::parse_mtdparts(value, capacity) != want,
            Err(_) => true,
        }
    }

    pub fn describe(&self) -> String {
        let env = match &self.mtdparts {
            Ok(v) => format!("mtdparts={v}"),
            Err(e) => format!("no valid env ({e})"),
        };
        let idblock = if &self.idblock_magic == b"RKNS" {
            "RKNS idblock".to_string()
        } else if self.idblock_magic == [0xFF; 4] {
            "no idblock (erased)".to_string()
        } else {
            format!("no RKNS idblock (starts {:02x?})", self.idblock_magic)
        };
        format!("SPI NOR {}: {env}; {idblock}", Size(self.sectors * SECTOR))
    }
}

/// Select the NOR and read what is on it (read-only).
pub fn probe(loader: &mut dyn Loader) -> Result<NorProbe> {
    let sectors = media::select(loader, Medium::Nor)?;
    let env_img = media::read(loader, nor::ENV.lba, nor::ENV.sectors, NOR_CHUNK)
        .context("reading the NOR env")?;
    let mut head = vec![0u8; SECTOR as usize];
    loader
        .read(nor::IDBLOCK.lba, &mut head)
        .context("reading the NOR idblock header")?;
    Ok(NorProbe {
        sectors,
        mtdparts: env::mtdparts(&env_img),
        idblock_magic: head[..4].try_into().unwrap(),
    })
}

/// Erase `region` and write `data` into it, then read it back.
fn write_region(
    loader: &mut dyn Loader,
    region: Region,
    data: &[u8],
    what: &str,
    report: &dyn Report,
) -> Result<()> {
    if data.len() as u64 > region.bytes() {
        bail!(
            "{what} ({}) does not fit in {}",
            Size(data.len() as u64),
            Size(region.bytes())
        );
    }
    media::erase(loader, region.lba, region.sectors, NOR_CHUNK, what, report)?;
    media::write_verified(loader, region.lba, data, NOR_CHUNK, what, report)
}

/// Put the bootloader on the NOR: the env, the idblock, and (when `probe`
/// says the layout was something else) an erased config region. Every
/// region is read back.
pub fn write_bootloader(
    loader: &mut dyn Loader,
    probe: &NorProbe,
    idblock: &Idblock,
    report: &dyn Report,
) -> Result<()> {
    media::select(loader, Medium::Nor)?;
    if probe.sectors < nor::MIN_SECTORS {
        bail!(
            "the NOR is {}, too small for the LeafKVM layout",
            Size(probe.sectors * SECTOR)
        );
    }
    write_region(loader, nor::ENV, &env::leafkvm(), "the env", report)?;
    write_region(loader, nor::IDBLOCK, idblock.data(), "the idblock", report)?;
    // The rest of the idblock partition was erased with it.
    let tail = idblock.data().len() as u64 / SECTOR;
    media::verify_filled(
        loader,
        nor::IDBLOCK.lba + tail,
        nor::IDBLOCK.sectors - tail,
        0xFF,
        NOR_CHUNK,
        "the rest of the idblock partition",
    )?;
    if probe.config_needs_erase() {
        let config = nor::config(probe.sectors);
        media::erase(
            loader,
            config.lba,
            config.sectors,
            NOR_CHUNK,
            "the config region",
            report,
        )?;
        media::verify_filled(
            loader,
            config.lba,
            config.sectors,
            0xFF,
            NOR_CHUNK,
            "the config region",
        )?;
    }
    Ok(())
}

/// The whole NOR.
pub fn dump(loader: &mut dyn Loader, report: &dyn Report) -> Result<Vec<u8>> {
    let sectors = media::select(loader, Medium::Nor)?;
    let mut out = Vec::with_capacity((sectors * SECTOR) as usize);
    let mut bar = report.progress_begin(sectors * SECTOR, "reading the NOR");
    let mut lba = 0;
    while lba < sectors {
        let n = NOR_CHUNK.min(sectors - lba);
        out.extend(media::read(loader, lba, n, NOR_CHUNK)?);
        lba += n;
        bar.inc(n * SECTOR);
    }
    bar.finish();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::Bus;
    use crate::fake::{FakeBus, Mode, Op, World};
    use crate::report::Recorder;

    fn loader(world: World) -> (FakeBus, Box<dyn Loader>) {
        let bus = FakeBus::new(world);
        let found = bus.scan().unwrap().remove(0);
        let l = bus.open_loader(&found).unwrap();
        (bus, l)
    }

    fn idblock() -> Idblock {
        Idblock::parse(crate::idblock::tests::synthetic()).unwrap()
    }

    #[test]
    fn blank_nor_gets_everything() {
        let (bus, mut l) = loader(World::new(Mode::Loader));
        let p = probe(&mut *l).unwrap();
        assert!(matches!(p.mtdparts, Err(EnvError::BadCrc)));
        assert!(p.config_needs_erase());
        write_bootloader(&mut *l, &p, &idblock(), &Recorder::default()).unwrap();
        let w = bus.world.borrow();
        assert_eq!(&w.nor[..65536], &env::leafkvm()[..]);
        let id = idblock();
        let at = (nor::IDBLOCK.lba * SECTOR) as usize;
        assert_eq!(&w.nor[at..at + id.data().len()], id.data());
        assert!(
            w.nor[at + id.data().len()..at + 1024 * 1024]
                .iter()
                .all(|&b| b == 0xFF)
        );
        // Every write is preceded by an erase of the same NOR region.
        let erases: Vec<_> = w
            .changes()
            .into_iter()
            .filter_map(|op| match op {
                Op::Erase {
                    medium: 9,
                    lba,
                    count,
                } => Some((*lba, *count)),
                _ => None,
            })
            .collect();
        assert_eq!(erases.first(), Some(&(0, 128)));
        assert!(erases.iter().all(|&(_, c)| c <= 128));
        assert!(erases.iter().any(|&(lba, _)| lba == nor::CONFIG_LBA));
    }

    #[test]
    fn leafkvm_nor_keeps_its_config() {
        let mut world = World::new(Mode::Loader);
        world.nor[..65536].copy_from_slice(&env::leafkvm());
        let config = (nor::CONFIG_LBA * SECTOR) as usize;
        world.nor[config..config + 8].copy_from_slice(b"littlefs");
        let (bus, mut l) = loader(world);
        let p = probe(&mut *l).unwrap();
        assert!(!p.config_needs_erase());
        write_bootloader(&mut *l, &p, &idblock(), &Recorder::default()).unwrap();
        assert_eq!(&bus.world.borrow().nor[config..config + 8], b"littlefs");
    }

    #[test]
    fn old_layout_config_is_erased() {
        let mut world = World::new(Mode::Loader);
        let old = env::build(&[
            "mtdparts=sfc_nor:64K(env),256K@64K(idblock),1024K(uboot),128K(resource)",
        ])
        .unwrap();
        world.nor[..65536].copy_from_slice(&old);
        let config = (nor::CONFIG_LBA * SECTOR) as usize;
        world.nor[config..config + 4].copy_from_slice(&[0xd0, 0x0d, 0xfe, 0xed]);
        let (bus, mut l) = loader(world);
        let p = probe(&mut *l).unwrap();
        assert!(p.config_needs_erase());
        write_bootloader(&mut *l, &p, &idblock(), &Recorder::default()).unwrap();
        assert!(bus.world.borrow().nor[config..].iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn a_bad_read_back_fails() {
        let mut world = World::new(Mode::Loader);
        world.faults.flip_on_read = Some(nor::IDBLOCK.lba + 1);
        let (_bus, mut l) = loader(world);
        let p = probe(&mut *l).unwrap();
        let err = write_bootloader(&mut *l, &p, &idblock(), &Recorder::default()).unwrap_err();
        assert!(format!("{err:#}").contains("did not read back"), "{err:#}");
    }

    #[test]
    fn wrong_storage_is_never_written() {
        let mut world = World::new(Mode::Loader);
        world.faults.storage_reports = Some(2);
        let (bus, mut l) = loader(world);
        assert!(probe(&mut *l).is_err());
        assert!(bus.world.borrow().changes().is_empty());
    }

    #[test]
    fn dump_reads_it_all() {
        let mut world = World::new(Mode::Loader);
        world.nor[12345] = 0x42;
        let (_bus, mut l) = loader(world);
        let d = dump(&mut *l, &Recorder::default()).unwrap();
        assert_eq!(d.len(), (crate::fake::NOR_SECTORS * SECTOR) as usize);
        assert_eq!(d[12345], 0x42);
    }
}
