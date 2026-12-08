//! A partial in-memory image of a block device, for code that wants
//! `Read + Write + Seek` over a whole disk (gptman) when only a few sectors
//! matter: the ones loaded from the device, and the ones written.
//!
//! Reading a sector that was never loaded is an error, so a parser cannot
//! silently read zeros where the disk holds data. Writing creates the
//! sector (zero-filled) if it was not loaded. [`SparseDisk::dirty`] lists
//! what changed, for the caller to write back.

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom, Write};

pub const SECTOR: u64 = 512;

pub struct SparseDisk {
    sectors: u64,
    pos: u64,
    /// Loaded or written sectors, and whether each was written.
    data: BTreeMap<u64, (Box<[u8; SECTOR as usize]>, bool)>,
}

impl SparseDisk {
    /// An empty image of a disk of `sectors` sectors.
    pub fn new(sectors: u64) -> SparseDisk {
        SparseDisk {
            sectors,
            pos: 0,
            data: BTreeMap::new(),
        }
    }

    /// Add sectors as read from the device, starting at `lba`.
    pub fn load(&mut self, lba: u64, bytes: &[u8]) {
        assert_eq!(bytes.len() as u64 % SECTOR, 0, "partial sector loaded");
        for (i, chunk) in bytes.chunks_exact(SECTOR as usize).enumerate() {
            let lba = lba + i as u64;
            assert!(
                lba < self.sectors,
                "sector {lba} is past the end of the disk"
            );
            self.data
                .insert(lba, (Box::new(chunk.try_into().unwrap()), false));
        }
    }

    /// Add `count` zeroed sectors at `lba` as if read from the device (not dirty).
    pub fn load_zeroed(&mut self, lba: u64, count: u64) {
        for lba in lba..lba + count {
            self.data
                .insert(lba, (Box::new([0; SECTOR as usize]), false));
        }
    }

    /// Runs of consecutive written sectors: (first sector, bytes).
    pub fn dirty(&self) -> Vec<(u64, Vec<u8>)> {
        let mut runs: Vec<(u64, Vec<u8>)> = Vec::new();
        for (&lba, (bytes, dirty)) in &self.data {
            if !dirty {
                continue;
            }
            match runs.last_mut() {
                Some((start, run)) if *start + run.len() as u64 / SECTOR == lba => {
                    run.extend_from_slice(&bytes[..])
                }
                _ => runs.push((lba, bytes.to_vec())),
            }
        }
        runs
    }

    /// The bytes of one loaded or written sector.
    #[cfg(test)]
    pub fn sector(&self, lba: u64) -> Option<&[u8; SECTOR as usize]> {
        self.data.get(&lba).map(|(b, _)| &**b)
    }

    pub fn clear_dirty(&mut self) {
        for (_, dirty) in self.data.values_mut() {
            *dirty = false;
        }
    }

    fn size(&self) -> u64 {
        self.sectors * SECTOR
    }
}

impl Read for SparseDisk {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.size() {
            return Ok(0);
        }
        let lba = self.pos / SECTOR;
        let off = (self.pos % SECTOR) as usize;
        let Some((bytes, _)) = self.data.get(&lba) else {
            return Err(io::Error::other(format!(
                "sector {lba} was not read from the device"
            )));
        };
        let n = buf.len().min(SECTOR as usize - off);
        buf[..n].copy_from_slice(&bytes[off..off + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for SparseDisk {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos >= self.size() {
            return Err(io::Error::other("write past the end of the disk"));
        }
        let lba = self.pos / SECTOR;
        let off = (self.pos % SECTOR) as usize;
        let (bytes, dirty) = self
            .data
            .entry(lba)
            .or_insert_with(|| (Box::new([0; SECTOR as usize]), false));
        let n = buf.len().min(SECTOR as usize - off);
        bytes[off..off + n].copy_from_slice(&buf[..n]);
        *dirty = true;
        self.pos += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for SparseDisk {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new = match pos {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.size().checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = new.ok_or_else(|| io::Error::other("seek out of range"))?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_what_was_loaded() {
        let mut d = SparseDisk::new(10);
        d.load(2, &[7u8; 1024]);
        d.seek(SeekFrom::Start(2 * SECTOR + 10)).unwrap();
        let mut buf = [0u8; 600];
        d.read_exact(&mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 7));
        d.seek(SeekFrom::Start(0)).unwrap();
        assert!(d.read(&mut buf).is_err());
        d.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(d.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn writes_are_tracked_in_runs() {
        let mut d = SparseDisk::new(10);
        d.load(0, &[1u8; 512 * 3]);
        assert!(d.dirty().is_empty());
        d.seek(SeekFrom::Start(500)).unwrap();
        d.write_all(&[2u8; 20]).unwrap();
        d.seek(SeekFrom::Start(9 * SECTOR + 1)).unwrap();
        d.write_all(&[3u8; 2]).unwrap();
        let dirty = d.dirty();
        assert_eq!(dirty.len(), 2);
        let (lba, bytes) = &dirty[0];
        assert_eq!((*lba, bytes.len()), (0, 1024));
        assert_eq!(&bytes[499..502], &[1, 2, 2]);
        assert_eq!(&bytes[518..522], &[2, 2, 1, 1]);
        let (lba, bytes) = &dirty[1];
        assert_eq!((*lba, bytes.len()), (9, 512));
        assert_eq!(&bytes[..4], &[0, 3, 3, 0]);
        d.seek(SeekFrom::End(0)).unwrap();
        assert!(d.write(&[0]).is_err());
        d.clear_dirty();
        assert!(d.dirty().is_empty());
    }
}
