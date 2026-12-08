//! Storage access through a loader: picking a medium (and checking the
//! loader really switched), and chunked reads, writes and erases, every
//! write read back.

use std::io::Read;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::board::{Capability, Loader, LoaderError, MAX_COMMAND_SECTORS, Medium};
use crate::layout::SECTOR;
use crate::report::Report;

/// Sectors per command on the SD card: 1 MiB (18 MiB/s against 10 at 64 KiB).
pub const SD_CHUNK: u64 = 2048;
/// Sectors per command on the NOR: one 64 KiB erase block, which finishes
/// well within the command timeout (the NOR writes at ~100 KiB/s).
pub const NOR_CHUNK: u64 = 128;
/// Sectors per erase command on the SD card.
pub const SD_ERASE_CHUNK: u64 = 32768;

pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
pub const ERASE_TIMEOUT: Duration = Duration::from_secs(30);

/// Check the loader can do what flashing needs; return its capabilities.
pub fn require_capabilities(loader: &mut dyn Loader) -> Result<Capability> {
    let cap = loader
        .capability()
        .context("reading the loader's capabilities")?;
    let missing = cap.missing_for_flashing();
    if !missing.is_empty() {
        bail!(
            "this loader cannot be flashed through (it lacks {}); is it the LeafKVM bootloader?",
            missing.join(", ")
        );
    }
    Ok(cap)
}

/// Select `medium` and confirm the loader reads back one of its storage
/// indices, so no write lands on the wrong medium. Returns its size in
/// sectors.
pub fn select(loader: &mut dyn Loader, medium: Medium) -> Result<u64> {
    let mut errors = Vec::new();
    for &index in medium.candidates() {
        match loader.switch_storage(index).and_then(|()| loader.storage()) {
            Ok(current) if medium.candidates().contains(&current) => {
                let sectors = loader
                    .sectors()
                    .with_context(|| format!("reading the size of the {medium}"))?;
                if sectors == 0 {
                    bail!("the {medium} reports a size of zero; is it there?");
                }
                return Ok(sectors);
            }
            Ok(current) => errors.push(format!("#{index}: the loader reports #{current}")),
            Err(LoaderError::Rejected { .. }) => {
                errors.push(format!("#{index}: refused"));
            }
            Err(e) => return Err(e).with_context(|| format!("selecting the {medium}")),
        }
    }
    let hint = match medium {
        Medium::Sd => " Is an SD card inserted?",
        Medium::Nor => "",
    };
    bail!(
        "the loader did not switch to the {medium} ({}).{hint}",
        errors.join("; ")
    )
}

/// Read `count` sectors at `lba`, `chunk` sectors per command.
pub fn read(loader: &mut dyn Loader, lba: u64, count: u64, chunk: u64) -> Result<Vec<u8>> {
    let mut out = vec![0u8; (count * SECTOR) as usize];
    for (i, buf) in out.chunks_mut((chunk * SECTOR) as usize).enumerate() {
        let at = lba + i as u64 * chunk;
        loader
            .read(at, buf)
            .with_context(|| format!("reading sector {at}"))?;
    }
    Ok(out)
}

/// Erase `count` sectors at `lba`, `chunk` sectors per command.
pub fn erase(
    loader: &mut dyn Loader,
    lba: u64,
    count: u64,
    chunk: u64,
    what: &str,
    report: &dyn Report,
) -> Result<()> {
    let chunk = chunk.min(MAX_COMMAND_SECTORS);
    let mut bar = report.progress_begin(count * SECTOR, &format!("erasing {what}"));
    loader.set_timeout(ERASE_TIMEOUT);
    let result = (|| -> Result<()> {
        let mut done = 0;
        while done < count {
            let n = chunk.min(count - done);
            loader
                .erase(lba + done, n)
                .with_context(|| format!("erasing sectors {}..{}", lba + done, lba + done + n))?;
            done += n;
            bar.inc(n * SECTOR);
        }
        Ok(())
    })();
    loader.set_timeout(COMMAND_TIMEOUT);
    result?;
    bar.finish();
    Ok(())
}

/// Write `data` (whole sectors) at `lba`, then read it back and compare.
pub fn write_verified(
    loader: &mut dyn Loader,
    lba: u64,
    data: &[u8],
    chunk: u64,
    what: &str,
    report: &dyn Report,
) -> Result<()> {
    write_stream(
        loader,
        lba,
        &mut std::io::Cursor::new(data),
        data.len() as u64,
        chunk,
        what,
        report,
    )?;
    verify_stream(
        loader,
        lba,
        &mut std::io::Cursor::new(data),
        data.len() as u64,
        chunk,
        what,
        report,
    )
}

/// Fill `buf` from `src`, as much as it has; returns how much was read.
fn read_full(src: &mut dyn Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match src.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// Write `size` bytes of `src` at `lba`, the last sector padded with zeros.
pub fn write_stream(
    loader: &mut dyn Loader,
    lba: u64,
    src: &mut dyn Read,
    size: u64,
    chunk: u64,
    what: &str,
    report: &dyn Report,
) -> Result<()> {
    let step = (chunk * SECTOR) as usize;
    let mut buf = vec![0u8; step];
    let mut bar = report.progress_begin(size, &format!("writing {what}"));
    let mut done = 0u64;
    while done < size {
        let want = (size - done).min(step as u64) as usize;
        let n = read_full(src, &mut buf[..want]).with_context(|| format!("reading {what}"))?;
        if n != want {
            bail!(
                "{what} ended after {} bytes, {size} expected",
                done + n as u64
            );
        }
        let padded = n.next_multiple_of(SECTOR as usize);
        buf[n..padded].fill(0);
        let at = lba + done / SECTOR;
        loader
            .write(at, &buf[..padded])
            .with_context(|| format!("writing {what} at sector {at}"))?;
        done += n as u64;
        bar.inc(n as u64);
    }
    bar.finish();
    Ok(())
}

/// Read back what [`write_stream`] wrote and compare it with `src`.
pub fn verify_stream(
    loader: &mut dyn Loader,
    lba: u64,
    src: &mut dyn Read,
    size: u64,
    chunk: u64,
    what: &str,
    report: &dyn Report,
) -> Result<()> {
    let step = (chunk * SECTOR) as usize;
    let mut want = vec![0u8; step];
    let mut got = vec![0u8; step];
    let mut bar = report.progress_begin(size, &format!("verifying {what}"));
    let (mut done, mut bad, mut first_bad) = (0u64, 0u64, None);
    while done < size {
        let len = (size - done).min(step as u64) as usize;
        let n = read_full(src, &mut want[..len]).with_context(|| format!("reading {what}"))?;
        if n != len {
            bail!(
                "{what} ended after {} bytes, {size} expected",
                done + n as u64
            );
        }
        let padded = n.next_multiple_of(SECTOR as usize);
        want[n..padded].fill(0);
        let at = lba + done / SECTOR;
        loader
            .read(at, &mut got[..padded])
            .with_context(|| format!("reading back {what} at sector {at}"))?;
        for (i, (w, g)) in want[..padded]
            .chunks(SECTOR as usize)
            .zip(got[..padded].chunks(SECTOR as usize))
            .enumerate()
        {
            if w != g {
                bad += 1;
                first_bad.get_or_insert(at + i as u64);
            }
        }
        done += n as u64;
        bar.inc(n as u64);
    }
    bar.finish();
    if bad > 0 {
        bail!(
            "{what} did not read back as written: {bad} bad sectors, the first at sector {}",
            first_bad.unwrap()
        );
    }
    Ok(())
}

/// Check that `count` sectors at `lba` read back as `fill` bytes.
pub fn verify_filled(
    loader: &mut dyn Loader,
    lba: u64,
    count: u64,
    fill: u8,
    chunk: u64,
    what: &str,
) -> Result<()> {
    let mut buf = vec![0u8; (chunk * SECTOR) as usize];
    let mut done = 0;
    while done < count {
        let n = chunk.min(count - done);
        let part = &mut buf[..(n * SECTOR) as usize];
        loader
            .read(lba + done, part)
            .with_context(|| format!("reading back {what}"))?;
        if let Some(pos) = part.iter().position(|&b| b != fill) {
            bail!(
                "{what} is not erased: sector {} holds {:#04x}",
                lba + done + pos as u64 / SECTOR,
                part[pos]
            );
        }
        done += n;
    }
    Ok(())
}
