//! An in-memory LeafKVM board and USB bus for tests: a NOR and an SD card,
//! the loader's commands, the mask ROM download, resets that take the
//! device off the bus and bring it back as something else after a while
//! (on a simulated clock), fault injection, and a log of every command.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Result, bail};

use crate::board::{
    Capability, Loader, LoaderError, LoaderResult, ResetTarget, STORAGE_SD0, STORAGE_SPI_NOR,
    Vendor,
};
use crate::bus::{Bus, Found, Gadget, Kind};
use crate::idblock::Area;
use crate::layout::SECTOR;
use crate::report::Report;

pub const NOR_SECTORS: u64 = 4096;
/// A 2 GiB card: room for the standard layout, kept sparse in memory.
pub const SD_SECTORS: u64 = 4 * 1024 * 1024;
pub const SERIAL: &str = "1e82aabbccdd0011";

/// What the board is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    MaskRom,
    Loader,
    /// Running Linux: its USB gadget is on the bus.
    Linux,
    /// Mid-reset: nothing on the bus.
    Off,
}

/// One thing the host did to the board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Capability,
    Switch(u8),
    Storage,
    Sectors,
    Read { medium: u8, lba: u64, count: u64 },
    Write { medium: u8, lba: u64, count: u64 },
    Erase { medium: u8, lba: u64, count: u64 },
    VendorIn(u8),
    VendorOut(u8),
    Reset(ResetTarget),
    Download(u16, usize),
    UartReset { maskrom: bool },
}

/// Ways to make the board misbehave.
#[derive(Debug, Default, Clone)]
pub struct Faults {
    /// Fail the loader command with this index in [`World::ops`] (a USB error).
    pub fail_at_op: Option<usize>,
    /// Corrupt reads of this sector (on any medium).
    pub flip_on_read: Option<u64>,
    /// The storage query always answers this.
    pub storage_reports: Option<u8>,
    /// The SD card is missing.
    pub no_sd: bool,
    /// Fail (once) a write command that covers this SD sector.
    pub fail_write_at: Option<u64>,
}

pub struct World {
    pub now_ms: u64,
    pub mode: Mode,
    /// Bumped on every re-enumeration; stale loader handles see a disconnect.
    generation: u64,
    pending: Option<(u64, Mode)>,
    pub ops: Vec<Op>,
    pub faults: Faults,
    pub nor: Vec<u8>,
    pub sd: BTreeMap<u64, Vec<u8>>,
    pub sd_sectors: u64,
    pub storage: Option<u8>,
    pub capability: [u8; 8],
    pub provision: [u8; 16],
    pub uuid: [u8; 16],
    pub key: [u8; 32],
    answer: Option<[u8; 32]>,
    /// Whether the running loader came in over a mask ROM download.
    ram_booted: bool,
    /// Set if anything but the download reached the mask ROM.
    pub maskrom_poisoned: bool,
    pub areas: Vec<(u16, Vec<u8>)>,
}

impl World {
    pub fn new(mode: Mode) -> World {
        let mut provision = [0u8; 16];
        provision[..4].copy_from_slice(
            &crate::otp::HwVersion {
                product: 0,
                major: 2,
                minor: 5,
            }
            .encode(),
        );
        provision[4] = 2; // key written and locked
        provision[5] = 1;
        World {
            now_ms: 0,
            mode,
            generation: 0,
            pending: None,
            ops: Vec::new(),
            faults: Faults::default(),
            nor: vec![0xFF; (NOR_SECTORS * SECTOR) as usize],
            sd: BTreeMap::new(),
            sd_sectors: SD_SECTORS,
            storage: Some(STORAGE_SPI_NOR),
            capability: [0x79, 0x0b, 0, 0, 0, 0, 0, 0xe0],
            provision,
            uuid: [7; 16],
            key: [0x5a; 32],
            answer: None,
            ram_booted: false,
            maskrom_poisoned: false,
            areas: Vec::new(),
        }
    }

    pub fn shared(self) -> Rc<RefCell<World>> {
        Rc::new(RefCell::new(self))
    }

    /// The fake device key's "encryption": XOR, which the fake server undoes.
    pub fn cipher(key: &[u8; 32], block: &[u8; 32]) -> [u8; 32] {
        std::array::from_fn(|i| block[i] ^ key[i])
    }

    fn go(&mut self, after_ms: u64, mode: Mode) {
        self.mode = Mode::Off;
        self.generation += 1;
        self.storage = None;
        self.answer = None;
        self.pending = Some((self.now_ms + after_ms, mode));
    }

    fn tick(&mut self) {
        if let Some((at, mode)) = self.pending
            && self.now_ms >= at
        {
            self.pending = None;
            self.mode = mode;
            self.generation += 1;
            if mode == Mode::Loader {
                // The loader starts on the NOR.
                self.storage = Some(STORAGE_SPI_NOR);
            }
        }
    }

    /// Bytes of SD sector `lba` (zeros if never written).
    pub fn sd_sector(&self, lba: u64) -> Vec<u8> {
        self.sd
            .get(&lba)
            .cloned()
            .unwrap_or_else(|| vec![0; SECTOR as usize])
    }

    pub fn sd_bytes(&self, lba: u64, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut at = lba;
        while out.len() < len {
            out.extend_from_slice(&self.sd_sector(at));
            at += 1;
        }
        out.truncate(len);
        out
    }

    /// The writes and erases, in order, with their media.
    pub fn changes(&self) -> Vec<&Op> {
        self.ops
            .iter()
            .filter(|op| matches!(op, Op::Write { .. } | Op::Erase { .. }))
            .collect()
    }
}

pub struct FakeBus {
    pub world: Rc<RefCell<World>>,
}

impl FakeBus {
    pub fn new(world: World) -> FakeBus {
        FakeBus {
            world: world.shared(),
        }
    }
}

impl Bus for FakeBus {
    fn scan(&self) -> Result<Vec<Found>> {
        let mut w = self.world.borrow_mut();
        w.tick();
        let (kind, bcd, product, serial) = match w.mode {
            Mode::MaskRom => (Kind::MaskRom, 0x0100, None, None),
            Mode::Loader => (
                Kind::Loader,
                0x0301,
                Some(crate::bus::LEAFKVM_LOADER_PRODUCT.to_string()),
                Some(SERIAL.to_string()),
            ),
            Mode::Linux | Mode::Off => return Ok(vec![]),
        };
        Ok(vec![Found {
            bus: "1".into(),
            address: (10 + w.generation % 100) as u8,
            port: "1-2".into(),
            vendor_id: 0x2207,
            product_id: 0x110F,
            bcd_device: bcd,
            manufacturer: product.as_ref().map(|_| "LeafKVM".to_string()),
            product,
            serial,
            driver: None,
            kind,
        }])
    }

    fn gadgets(&self) -> Result<Vec<Gadget>> {
        let mut w = self.world.borrow_mut();
        w.tick();
        Ok(match w.mode {
            Mode::Linux => vec![Gadget {
                location: "1-2".into(),
                serial: Some(crate::otp::device_id(SERIAL)),
            }],
            _ => vec![],
        })
    }

    fn open_loader(&self, found: &Found) -> Result<Box<dyn Loader>> {
        let w = self.world.borrow();
        if w.mode != Mode::Loader || found.kind != Kind::Loader {
            bail!("{} is not a LeafKVM loader", found.describe());
        }
        Ok(Box::new(FakeLoader {
            world: self.world.clone(),
            generation: w.generation,
        }))
    }

    fn maskrom_download(&self, found: &Found, areas: &[Area], _report: &dyn Report) -> Result<()> {
        let mut w = self.world.borrow_mut();
        if w.mode != Mode::MaskRom || found.kind != Kind::MaskRom {
            bail!("{} is not in the mask ROM", found.describe());
        }
        if w.maskrom_poisoned {
            bail!("the mask ROM refused the download");
        }
        for a in areas {
            w.ops.push(Op::Download(a.area, a.data.len()));
            w.areas.push((a.area, a.data.to_vec()));
        }
        if areas.last().map(|a| a.area) == Some(crate::idblock::AREA_472) {
            w.go(2000, Mode::Loader);
            w.ram_booted = true;
            w.provision[6] = 1;
        }
        Ok(())
    }

    fn sleep(&self, duration: Duration) {
        let mut w = self.world.borrow_mut();
        w.now_ms += duration.as_millis() as u64;
        w.tick();
    }
}

/// The fake board's debug UART reset lines.
pub struct FakeUart {
    pub world: Rc<RefCell<World>>,
}

impl crate::uart::ResetLines for FakeUart {
    fn reset(&mut self, maskrom: bool) -> Result<()> {
        let mut w = self.world.borrow_mut();
        w.ops.push(Op::UartReset { maskrom });
        w.ram_booted = false;
        w.provision[6] = 0;
        w.go(500, if maskrom { Mode::MaskRom } else { Mode::Linux });
        Ok(())
    }
}

pub struct FakeLoader {
    world: Rc<RefCell<World>>,
    generation: u64,
}

impl FakeLoader {
    /// Log `op` and decide whether the command goes through.
    fn begin(&self, op: Op) -> LoaderResult<std::cell::RefMut<'_, World>> {
        let mut w = self.world.borrow_mut();
        w.tick();
        if w.mode == Mode::MaskRom {
            w.maskrom_poisoned = true;
        }
        if w.mode != Mode::Loader || w.generation != self.generation {
            return Err(LoaderError::Disconnected);
        }
        let index = w.ops.len();
        w.ops.push(op);
        if w.faults.fail_at_op == Some(index) {
            return Err(LoaderError::Usb("injected failure".into()));
        }
        Ok(w)
    }

    fn medium(w: &World) -> LoaderResult<u8> {
        w.storage.ok_or(LoaderError::Rejected { code: 0x14 })
    }

    fn range(w: &World, medium: u8, lba: u64, count: u64) -> LoaderResult<()> {
        let total = if medium == STORAGE_SPI_NOR {
            NOR_SECTORS
        } else {
            w.sd_sectors
        };
        if lba + count > total {
            return Err(LoaderError::Rejected { code: 0x14 });
        }
        Ok(())
    }
}

impl Loader for FakeLoader {
    fn describe(&self) -> String {
        "fake LeafKVM loader".into()
    }

    fn serial(&self) -> Option<String> {
        Some(SERIAL.into())
    }

    fn capability(&mut self) -> LoaderResult<Capability> {
        let w = self.begin(Op::Capability)?;
        Ok(Capability(w.capability))
    }

    fn switch_storage(&mut self, index: u8) -> LoaderResult<()> {
        let mut w = self.begin(Op::Switch(index))?;
        match index {
            STORAGE_SPI_NOR => w.storage = Some(index),
            STORAGE_SD0 if !w.faults.no_sd => w.storage = Some(index),
            _ => return Err(LoaderError::Rejected { code: 0x2A }),
        }
        Ok(())
    }

    fn storage(&mut self) -> LoaderResult<u8> {
        let w = self.begin(Op::Storage)?;
        if let Some(index) = w.faults.storage_reports {
            return Ok(index);
        }
        w.storage.ok_or(LoaderError::Protocol(
            "storage reply 0 is not one-hot".into(),
        ))
    }

    fn sectors(&mut self) -> LoaderResult<u64> {
        let w = self.begin(Op::Sectors)?;
        Ok(match w.storage {
            Some(STORAGE_SPI_NOR) => NOR_SECTORS,
            Some(_) => w.sd_sectors,
            None => 0,
        })
    }

    fn read(&mut self, lba: u64, buf: &mut [u8]) -> LoaderResult<()> {
        let count = buf.len() as u64 / SECTOR;
        let medium = Self::medium(&self.world.borrow())?;
        let w = self.begin(Op::Read { medium, lba, count })?;
        Self::range(&w, medium, lba, count)?;
        for (i, sector) in buf.chunks_mut(SECTOR as usize).enumerate() {
            let at = lba + i as u64;
            if medium == STORAGE_SPI_NOR {
                let off = (at * SECTOR) as usize;
                sector.copy_from_slice(&w.nor[off..off + SECTOR as usize]);
            } else {
                sector.copy_from_slice(&w.sd_sector(at));
            }
            if w.faults.flip_on_read == Some(at) {
                sector[7] ^= 0x10;
            }
        }
        Ok(())
    }

    fn write(&mut self, lba: u64, data: &[u8]) -> LoaderResult<()> {
        let count = data.len() as u64 / SECTOR;
        let medium = Self::medium(&self.world.borrow())?;
        let mut w = self.begin(Op::Write { medium, lba, count })?;
        Self::range(&w, medium, lba, count)?;
        if medium != STORAGE_SPI_NOR
            && let Some(at) = w.faults.fail_write_at
            && (lba..lba + count).contains(&at)
        {
            w.faults.fail_write_at = None;
            return Err(LoaderError::Usb("injected failure".into()));
        }
        for (i, sector) in data.chunks(SECTOR as usize).enumerate() {
            let at = lba + i as u64;
            if medium == STORAGE_SPI_NOR {
                // NOR programming only clears bits.
                let off = (at * SECTOR) as usize;
                for (d, s) in w.nor[off..off + SECTOR as usize].iter_mut().zip(sector) {
                    *d &= s;
                }
            } else {
                w.sd.insert(at, sector.to_vec());
            }
        }
        Ok(())
    }

    fn erase(&mut self, lba: u64, count: u64) -> LoaderResult<()> {
        let medium = Self::medium(&self.world.borrow())?;
        let mut w = self.begin(Op::Erase { medium, lba, count })?;
        Self::range(&w, medium, lba, count)?;
        if medium == STORAGE_SPI_NOR {
            let (a, b) = ((lba * SECTOR) as usize, ((lba + count) * SECTOR) as usize);
            w.nor[a..b].fill(0xFF);
        } else {
            let keys: Vec<u64> = w.sd.range(lba..lba + count).map(|(&k, _)| k).collect();
            for k in keys {
                w.sd.remove(&k);
            }
        }
        Ok(())
    }

    fn vendor_in(&mut self, cmd: Vendor, _opcode: u8, buf: &mut [u8]) -> LoaderResult<()> {
        let mut w = self.begin(Op::VendorIn(cmd.code()))?;
        match (cmd, buf.len()) {
            (Vendor::ProvisionState, 16) => buf.copy_from_slice(&w.provision),
            (Vendor::OemResult, 32) => match w.answer.take() {
                Some(a) => buf.copy_from_slice(&a),
                None => return Err(LoaderError::Rejected { code: 0xC1 }),
            },
            (Vendor::ReadOtp, 17) => {
                buf[0] = 17;
                buf[1..].copy_from_slice(&w.uuid);
            }
            _ => return Err(LoaderError::Rejected { code: cmd.code() }),
        }
        Ok(())
    }

    fn vendor_out(&mut self, cmd: Vendor, opcode: u8, data: &[u8]) -> LoaderResult<()> {
        let mut w = self.begin(Op::VendorOut(cmd.code()))?;
        match (cmd, opcode, data.len()) {
            (Vendor::OemCipher, 0, 32) => {
                let key = w.key;
                w.answer = Some(World::cipher(&key, data.try_into().unwrap()));
                Ok(())
            }
            _ => Err(LoaderError::Rejected { code: cmd.code() }),
        }
    }

    fn reset(&mut self, target: ResetTarget) -> LoaderResult<()> {
        let mut w = self.begin(Op::Reset(target))?;
        w.ram_booted = false;
        w.provision[6] = 0;
        match target {
            ResetTarget::Normal => w.go(5000, Mode::Linux),
            ResetTarget::MaskRom => w.go(1000, Mode::MaskRom),
            ResetTarget::Loader => w.go(2000, Mode::Loader),
        }
        Ok(())
    }

    fn set_timeout(&mut self, _timeout: Duration) {}
}

impl World {
    /// What the board boots: the active slot's filesystem label and
    /// PARTUUID, read from the fake card as the bootloader would.
    pub fn booted(&self) -> Option<(String, String)> {
        use crate::layout::{CardTable, GPT_BACKUP_SECTORS, GPT_PRIMARY_READ_SECTORS};
        let mut disk = crate::sparse::SparseDisk::new(self.sd_sectors);
        disk.load(
            0,
            &self.sd_bytes(0, (GPT_PRIMARY_READ_SECTORS * SECTOR) as usize),
        );
        let backup = self.sd_sectors - GPT_BACKUP_SECTORS;
        disk.load(
            backup,
            &self.sd_bytes(backup, (GPT_BACKUP_SECTORS * SECTOR) as usize),
        );
        let gpt = gptman::GPT::read_from(&mut disk, SECTOR).ok()?;
        let slot = CardTable::from_gpt(&gpt).active_slot()?;
        let (_, entry) = gpt
            .iter()
            .find(|(_, e)| e.is_used() && e.partition_name.as_str() == slot.name())?;
        let head = self.sd_bytes(entry.starting_lba, crate::fsinfo::HEAD_LEN);
        let fs = crate::fsinfo::inspect(&head)?;
        Some((fs.label, crate::sd::partuuid(&entry.unique_partition_guid)))
    }
}

/// The fake board's debug UART: reset lines and a console.
pub struct FakeUartHost {
    pub world: Rc<RefCell<World>>,
    pub commands: Vec<String>,
}

impl FakeUartHost {
    pub fn new(world: Rc<RefCell<World>>) -> FakeUartHost {
        FakeUartHost {
            world,
            commands: Vec::new(),
        }
    }
}

impl crate::entry::UartHost for FakeUartHost {
    fn port(&self) -> Option<std::path::PathBuf> {
        Some("/dev/fake-uart".into())
    }

    fn reset(&mut self, maskrom: bool) -> Result<()> {
        FakeUart {
            world: self.world.clone(),
        }
        .reset_lines(maskrom)
    }

    fn run(&mut self, cmd: &str, _timeout: Duration) -> Result<(String, i32)> {
        self.commands.push(cmd.to_string());
        let mut w = self.world.borrow_mut();
        // Logging in waits for the system to boot.
        for _ in 0..600 {
            if w.mode == Mode::Linux {
                break;
            }
            w.now_ms += 100;
            w.tick();
        }
        if w.mode != Mode::Linux {
            bail!("no login prompt");
        }
        let (label, uuid) = w.booted().unwrap_or_default();
        Ok((
            format!(
                "HW_LABEL=0002\nSW_VERSION=0037\nFIRMWARE_LABEL={label}\nquiet root=PARTUUID={uuid} rootwait"
            ),
            0,
        ))
    }

    fn fire(&mut self, cmd: &str) -> Result<()> {
        self.commands.push(cmd.to_string());
        let mut w = self.world.borrow_mut();
        if w.mode != Mode::Linux {
            bail!("no shell on the console");
        }
        if cmd == "reboot loader" {
            w.go(3000, Mode::Loader);
        } else if cmd == crate::uart::MASKROM_DEVMEM {
            w.go(1000, Mode::MaskRom);
        }
        Ok(())
    }
}

impl FakeUart {
    fn reset_lines(&mut self, maskrom: bool) -> Result<()> {
        crate::uart::ResetLines::reset(self, maskrom)
    }
}
