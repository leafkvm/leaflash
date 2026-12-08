//! What a rootfs image is: its filesystem (ext2/3/4 or EROFS, by the
//! superblock 1 KiB in) and its volume label, and what a LeafKVM firmware
//! label says.
//!
//! LeafKVM firmware is labelled `lks-XXXX-YYYYvv`: `XXXX` the board (product
//! and hardware major, two hex digits each), `YYYY` the firmware version and
//! `vv` the variant (`se`, `ne`), as br-external's release scripts name it
//! and `get-system-version` reads it.

use std::fmt;

/// The first bytes of an image [`inspect`] looks at.
pub const HEAD_LEN: usize = 2048;

const EXT_MAGIC: u16 = 0xEF53;
const EROFS_MAGIC: u32 = 0xE0F5_E1E2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsType {
    Ext2,
    Ext3,
    Ext4,
    Erofs,
}

impl fmt::Display for FsType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FsType::Ext2 => "ext2",
            FsType::Ext3 => "ext3",
            FsType::Ext4 => "ext4",
            FsType::Erofs => "EROFS",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsInfo {
    pub fs: FsType,
    pub label: String,
}

/// Sniff the filesystem and label from the first [`HEAD_LEN`] bytes of an
/// image (or partition). None if it is neither ext nor EROFS.
pub fn inspect(head: &[u8]) -> Option<FsInfo> {
    let sb = head.get(1024..2048)?;
    let u16_at = |at: usize| u16::from_le_bytes([sb[at], sb[at + 1]]);
    let u32_at = |at: usize| u32::from_le_bytes(sb[at..at + 4].try_into().unwrap());
    let label = |raw: &[u8]| {
        String::from_utf8_lossy(raw)
            .trim_end_matches('\0')
            .to_string()
    };
    if u16_at(56) == EXT_MAGIC {
        // blkid's rule: ext4 if any feature ext3 lacks, ext3 if journalled.
        const COMPAT_HAS_JOURNAL: u32 = 0x4;
        const INCOMPAT_EXT3: u32 = 0x2 | 0x4 | 0x10;
        const RO_COMPAT_EXT3: u32 = 0x1 | 0x2 | 0x4;
        let (compat, incompat, ro_compat) = (u32_at(92), u32_at(96), u32_at(100));
        let fs = if incompat & !INCOMPAT_EXT3 != 0 || ro_compat & !RO_COMPAT_EXT3 != 0 {
            FsType::Ext4
        } else if compat & COMPAT_HAS_JOURNAL != 0 {
            FsType::Ext3
        } else {
            FsType::Ext2
        };
        return Some(FsInfo {
            fs,
            label: label(&sb[120..136]),
        });
    }
    if u32_at(0) == EROFS_MAGIC {
        return Some(FsInfo {
            fs: FsType::Erofs,
            label: label(&sb[64..80]),
        });
    }
    None
}

/// A parsed `lks-XXXX-YYYYvv` label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareLabel {
    pub product: u8,
    pub major: u8,
    pub version: u32,
    pub variant: String,
}

impl FirmwareLabel {
    pub fn parse(label: &str) -> Option<FirmwareLabel> {
        let rest = label.strip_prefix("lks-")?;
        let (board, rest) = rest.split_once('-')?;
        if board.len() != 4 || !board.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let version = rest.get(..4)?;
        if !version.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let variant = &rest[4..];
        if !variant.bytes().all(|b| b.is_ascii_lowercase()) {
            return None;
        }
        Some(FirmwareLabel {
            product: u8::from_str_radix(&board[..2], 16).ok()?,
            major: u8::from_str_radix(&board[2..], 16).ok()?,
            version: version.parse().ok()?,
            variant: variant.to_string(),
        })
    }
}

impl fmt::Display for FirmwareLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "lks-{:02x}{:02x}-{:04}{}",
            self.product, self.major, self.version, self.variant
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fake EROFS image head with `label`.
    pub(crate) fn erofs_head(label: &str) -> Vec<u8> {
        let mut head = vec![0u8; HEAD_LEN];
        head[1024..1028].copy_from_slice(&EROFS_MAGIC.to_le_bytes());
        head[1024 + 64..1024 + 64 + label.len()].copy_from_slice(label.as_bytes());
        head
    }

    fn ext_head(label: &str, compat: u32, incompat: u32) -> Vec<u8> {
        let mut head = vec![0u8; HEAD_LEN];
        let sb = &mut head[1024..];
        sb[56..58].copy_from_slice(&EXT_MAGIC.to_le_bytes());
        sb[92..96].copy_from_slice(&compat.to_le_bytes());
        sb[96..100].copy_from_slice(&incompat.to_le_bytes());
        sb[120..120 + label.len()].copy_from_slice(label.as_bytes());
        head
    }

    #[test]
    fn sniffs() {
        assert_eq!(
            inspect(&erofs_head("lks-0002-0037se")),
            Some(FsInfo {
                fs: FsType::Erofs,
                label: "lks-0002-0037se".into()
            })
        );
        assert_eq!(
            inspect(&ext_head("leafkvm-0011", 0, 0)).unwrap().fs,
            FsType::Ext2
        );
        assert_eq!(inspect(&ext_head("x", 4, 0)).unwrap().fs, FsType::Ext3);
        let ext4 = inspect(&ext_head("lks-0002-0038ne", 4, 0x40 | 0x2)).unwrap();
        assert_eq!(ext4.fs, FsType::Ext4);
        assert_eq!(ext4.label, "lks-0002-0038ne");
        assert_eq!(inspect(&[0u8; HEAD_LEN]), None);
        assert_eq!(inspect(&[0u8; 100]), None);
    }

    #[test]
    fn labels() {
        let l = FirmwareLabel::parse("lks-0002-0037se").unwrap();
        assert_eq!((l.product, l.major, l.version), (0, 2, 37));
        assert_eq!(l.variant, "se");
        assert_eq!(l.to_string(), "lks-0002-0037se");
        assert_eq!(FirmwareLabel::parse("lks-0a12-1234ne").unwrap().major, 0x12);
        for bad in [
            "leafkvm-0011",
            "lks-002-0037se",
            "lks-0002-37se",
            "lks-00x2-0037se",
            "lks-0002-0037SE",
            "lks-0002",
        ] {
            assert_eq!(FirmwareLabel::parse(bad), None, "{bad}");
        }
    }
}
