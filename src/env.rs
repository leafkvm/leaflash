//! The environment image at the start of the SPI NOR (`env.img`).
//!
//! The NOR has no partition table of its own; the bootloader finds its
//! partitions through an `mtdparts=` variable in this image. The format is
//! what rv1126b-spl-rs `lib/protocols/src/env.rs` reads (a port of U-Boot's
//! `env/envf.c` and `disk/part_env.c`):
//!
//! - 64 KiB in all;
//! - a little-endian CRC32 (IEEE) at offset 0, over bytes 4..65536;
//! - NUL-terminated `name=value` entries, an empty entry (a double NUL)
//!   ending the list, and NUL padding.
//!
//! leaflash generates the image rather than shipping one: [`leafkvm`] is
//! byte-for-byte the `env.img` the factory flashes.

use std::fmt;

use thiserror::Error;

/// Size of the env image, and of the `env` NOR partition.
pub const ENV_SIZE: usize = 64 * 1024;

/// The LeafKVM NOR layout: the env, the idblock the mask ROM boots, and the
/// bootloader's littlefs `config` partition taking the rest.
pub const LEAFKVM_MTDPARTS: &str = "mtdparts=sfc_nor:64K(env),1024K@64K(idblock),-(config)";

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EnvError {
    #[error("the env image is {0} bytes, not {ENV_SIZE}")]
    BadSize(usize),
    #[error("the env image fails its CRC (blank or damaged)")]
    BadCrc,
    #[error("the env has no mtdparts variable")]
    NoTable,
    #[error("malformed mtdparts value: {0}")]
    Malformed(String),
    #[error("env entry {0:?} is not name=value text without NULs")]
    BadEntry(String),
    #[error("the env entries do not fit in {ENV_SIZE} bytes")]
    TooLarge,
}

/// Build an env image holding `entries` (each `name=value`), in order.
pub fn build(entries: &[&str]) -> Result<Vec<u8>, EnvError> {
    let mut img = vec![0u8; ENV_SIZE];
    let mut at = 4;
    for entry in entries {
        if entry.is_empty() || entry.contains('\0') || !entry.contains('=') {
            return Err(EnvError::BadEntry(entry.to_string()));
        }
        // The entry, its NUL, and room for the final NUL that ends the list.
        let end = at + entry.len();
        if end + 2 > ENV_SIZE {
            return Err(EnvError::TooLarge);
        }
        img[at..end].copy_from_slice(entry.as_bytes());
        at = end + 1;
    }
    let crc = crc32fast::hash(&img[4..]);
    img[..4].copy_from_slice(&crc.to_le_bytes());
    Ok(img)
}

/// The LeafKVM env image: [`LEAFKVM_MTDPARTS`] and nothing else.
pub fn leafkvm() -> Vec<u8> {
    build(&[LEAFKVM_MTDPARTS]).expect("the LeafKVM env fits")
}

/// The `name=value` entries of a CRC-valid env image.
pub fn entries(img: &[u8]) -> Result<Vec<String>, EnvError> {
    if img.len() != ENV_SIZE {
        return Err(EnvError::BadSize(img.len()));
    }
    let crc = u32::from_le_bytes([img[0], img[1], img[2], img[3]]);
    if crc32fast::hash(&img[4..]) != crc {
        return Err(EnvError::BadCrc);
    }
    Ok(img[4..]
        .split(|&b| b == 0)
        .take_while(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect())
}

/// The value of the `mtdparts` variable of a CRC-valid env image.
pub fn mtdparts(img: &[u8]) -> Result<String, EnvError> {
    entries(img)?
        .into_iter()
        .find_map(|e| e.strip_prefix("mtdparts=").map(str::to_owned))
        .ok_or(EnvError::NoTable)
}

/// One mtdparts entry, in bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtdPart {
    pub name: String,
    pub offset: u64,
    pub size: u64,
}

impl fmt::Display for MtdPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at {:#x}, {} KiB",
            self.name,
            self.offset,
            self.size / 1024
        )
    }
}

/// Parse an mtdparts value (`<mtd-id>:<size>[@<offset>](<name>),...`) the
/// way the bootloader does: `0x` hex or decimal with K/M/G/T/P/E suffixes,
/// `-` for the rest of a `capacity`-byte device (last entry only), and an
/// offset defaulting to the end of the previous entry. A leading
/// `mtdparts=` is accepted.
pub fn parse_mtdparts(value: &str, capacity: u64) -> Result<Vec<MtdPart>, EnvError> {
    let bad = |why: &str| EnvError::Malformed(format!("{why} in {value:?}"));
    let value = value.strip_prefix("mtdparts=").unwrap_or(value);
    let (_, mut rest) = value.split_once(':').ok_or_else(|| bad("no ':'"))?;
    let mut parts = Vec::new();
    let mut running = 0u64;
    loop {
        let fill = rest.starts_with('-');
        let size = if fill {
            rest = &rest[1..];
            None
        } else {
            Some(parse_size(&mut rest).ok_or_else(|| bad("bad size"))?)
        };
        let offset = if let Some(r) = rest.strip_prefix('@') {
            rest = r;
            parse_size(&mut rest).ok_or_else(|| bad("bad offset"))?
        } else {
            running
        };
        let r = rest.strip_prefix('(').ok_or_else(|| bad("no '('"))?;
        let (name, r) = r.split_once(')').ok_or_else(|| bad("no ')'"))?;
        rest = r;
        let size = match size {
            Some(size) => size,
            None => capacity
                .checked_sub(offset)
                .ok_or_else(|| bad("'-' past the end of the device"))?,
        };
        running = offset
            .checked_add(size)
            .ok_or_else(|| bad("size overflow"))?;
        parts.push(MtdPart {
            name: name.to_string(),
            offset,
            size,
        });
        match rest.strip_prefix(',') {
            None if rest.is_empty() => return Ok(parts),
            Some(r) if !fill => rest = r,
            _ => return Err(bad("trailing text")),
        }
    }
}

/// A number as U-Boot's memparse reads it; consumes what it parses.
fn parse_size(rest: &mut &str) -> Option<u64> {
    let s = *rest;
    let (digits, radix) = match s.get(..2) {
        Some("0x" | "0X") if s.len() > 2 => (&s[2..], 16),
        _ => (s, 10),
    };
    let used = digits
        .find(|c: char| !c.is_digit(radix))
        .unwrap_or(digits.len());
    if used == 0 {
        return None;
    }
    let mut value = u64::from_str_radix(&digits[..used], radix).ok()?;
    let mut tail = &digits[used..];
    let shift = match tail.chars().next() {
        Some('K' | 'k') => 10,
        Some('M' | 'm') => 20,
        Some('G' | 'g') => 30,
        Some('T' | 't') => 40,
        Some('P' | 'p') => 50,
        Some('E' | 'e') => 60,
        _ => 0,
    };
    if shift != 0 {
        value = value.checked_mul(1u64 << shift)?;
        tail = &tail[1..];
    }
    *rest = tail;
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use md5::{Digest, Md5};

    const NOR_2M: u64 = 2 * 1024 * 1024;

    #[test]
    fn leafkvm_env_is_the_factory_image() {
        let img = leafkvm();
        assert_eq!(img.len(), ENV_SIZE);
        assert_eq!(
            hex::encode(Md5::digest(&img)),
            "b3c5446ce43be3f41c792b50e233c4e7"
        );
        assert_eq!(
            u32::from_le_bytes(img[..4].try_into().unwrap()),
            0x627b_e8cc
        );
        assert_eq!(
            &img[4..4 + LEAFKVM_MTDPARTS.len()],
            LEAFKVM_MTDPARTS.as_bytes()
        );
        assert!(img[4 + LEAFKVM_MTDPARTS.len()..].iter().all(|&b| b == 0));
    }

    /// A factory env.img, when `LEAFLASH_ENV_IMG` names one.
    #[test]
    fn matches_a_factory_env_file() {
        if let Ok(path) = std::env::var("LEAFLASH_ENV_IMG") {
            assert_eq!(std::fs::read(path).unwrap(), leafkvm());
        }
    }

    #[test]
    fn round_trip() {
        let img = build(&["a=1", LEAFKVM_MTDPARTS, "bootdelay=0"]).unwrap();
        assert_eq!(
            entries(&img).unwrap(),
            vec!["a=1", LEAFKVM_MTDPARTS, "bootdelay=0"]
        );
        assert_eq!(mtdparts(&img).unwrap(), &LEAFKVM_MTDPARTS[9..]);
    }

    #[test]
    fn rejects_bad_images() {
        let mut img = leafkvm();
        img[100] = 1;
        assert_eq!(entries(&img), Err(EnvError::BadCrc));
        assert_eq!(entries(&vec![0xff; ENV_SIZE]), Err(EnvError::BadCrc));
        assert_eq!(entries(&img[..100]), Err(EnvError::BadSize(100)));
        let img = build(&["a=1"]).unwrap();
        assert_eq!(mtdparts(&img), Err(EnvError::NoTable));
        assert!(build(&["noequals"]).is_err());
        assert!(build(&["a=\0"]).is_err());
        let long = format!("a={}", "x".repeat(ENV_SIZE));
        assert_eq!(build(&[&long]), Err(EnvError::TooLarge));
    }

    #[test]
    fn leafkvm_layout() {
        let parts = parse_mtdparts(LEAFKVM_MTDPARTS, NOR_2M).unwrap();
        let named: Vec<_> = parts
            .iter()
            .map(|p| (p.name.as_str(), p.offset, p.size))
            .collect();
        assert_eq!(
            named,
            vec![
                ("env", 0, 64 * 1024),
                ("idblock", 64 * 1024, 1024 * 1024),
                ("config", 1088 * 1024, NOR_2M - 1088 * 1024),
            ]
        );
    }

    #[test]
    fn old_uboot_layout() {
        let parts = parse_mtdparts(
            "sfc_nor:64K(env),256K@64K(idblock),1024K(uboot),128K(resource)",
            NOR_2M,
        )
        .unwrap();
        assert_eq!(parts[2].offset, 320 * 1024);
        assert_eq!(parts[3].offset, 1344 * 1024);
        assert_eq!(parts[3].size, 128 * 1024);
    }

    #[test]
    fn numbers() {
        let parts = parse_mtdparts("x:0x10000(a),0x100k@0x20000(b),1M(c)", NOR_2M).unwrap();
        assert_eq!((parts[0].offset, parts[0].size), (0, 0x10000));
        assert_eq!((parts[1].offset, parts[1].size), (0x20000, 0x40000));
        assert_eq!((parts[2].offset, parts[2].size), (0x60000, 0x100000));
    }

    #[test]
    fn malformed() {
        for bad in [
            "64K(env)",
            "x:64K",
            "x:(env)",
            "x:64K(env",
            "x:-(a),64K(b)",
            "x:64K(a);",
            "x:-@4M(a)",
        ] {
            assert!(parse_mtdparts(bad, NOR_2M).is_err(), "{bad} parsed");
        }
    }
}
