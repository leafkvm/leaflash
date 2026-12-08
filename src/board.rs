//! A board in loader mode, as the rest of leaflash talks to it: one trait
//! ([`Loader`]) over the handful of rockusb commands flashing needs, so the
//! flows run the same against the real USB device and an in-memory fake.

use std::fmt;
use std::time::Duration;

use thiserror::Error;

/// rockusb storage indices (bit positions of the BOOT_TYPE mask).
pub const STORAGE_SD0: u8 = 2;
/// What Rockchip's own usbplug calls the SD slot.
pub const STORAGE_SD1: u8 = 3;
pub const STORAGE_SPI_NOR: u8 = 9;

/// The storage media of a LeafKVM board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Medium {
    Sd,
    Nor,
}

impl Medium {
    /// The storage indices that select this medium; the loader must read
    /// back as one of them before anything is written.
    pub fn candidates(self) -> &'static [u8] {
        match self {
            Medium::Sd => &[STORAGE_SD0, STORAGE_SD1],
            Medium::Nor => &[STORAGE_SPI_NOR],
        }
    }
}

impl fmt::Display for Medium {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Medium::Sd => "SD card",
            Medium::Nor => "SPI NOR",
        })
    }
}

/// The custom commands leaflash sends, and the only ones it can: the
/// LeafKVM loader's OTP *burning* commands (0xC3, 0xC4, 0xC5) are
/// deliberately not representable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    /// 0xC0 OUT 32: AES-256-ECB a block with the device key (opcode 0
    /// encrypts, 1 decrypts); the answer is read with [`Vendor::OemResult`].
    OemCipher,
    /// 0xC1 IN 32: the answer to the last [`Vendor::OemCipher`].
    OemResult,
    /// 0xC2 IN 16: the OTP provisioning state (read-only).
    ProvisionState,
    /// 0x2C IN 17: READ_OTP_DATA, the SoC's unique id after a status byte.
    ReadOtp,
}

impl Vendor {
    pub fn code(self) -> u8 {
        match self {
            Vendor::OemCipher => 0xC0,
            Vendor::OemResult => 0xC1,
            Vendor::ProvisionState => 0xC2,
            Vendor::ReadOtp => 0x2C,
        }
    }
}

/// The rockusb reset sub-codes a LeafKVM loader knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetTarget {
    /// Reboot and boot normally.
    Normal,
    /// Reset into the mask ROM (USB download mode).
    MaskRom,
    /// Reboot straight back into loader mode.
    Loader,
}

impl ResetTarget {
    pub fn subcode(self) -> u8 {
        match self {
            ResetTarget::Normal => 0,
            ResetTarget::MaskRom => 3,
            ResetTarget::Loader => 6,
        }
    }
}

impl fmt::Display for ResetTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ResetTarget::Normal => "normal boot",
            ResetTarget::MaskRom => "the mask ROM",
            ResetTarget::Loader => "loader mode",
        })
    }
}

/// The loader's capability word (READ_CAPABILITY).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capability(pub [u8; 8]);

impl Capability {
    const BITS: [(usize, u8, &'static str); 13] = [
        (0, 0x01, "direct-lba"),
        (0, 0x02, "vendor-storage"),
        (0, 0x04, "first-4m"),
        (0, 0x08, "read-lba"),
        (0, 0x20, "com-log"),
        (0, 0x40, "idb-config"),
        (0, 0x80, "secure-mode"),
        (1, 0x01, "new-idb"),
        (1, 0x02, "switch-storage"),
        (1, 0x08, "read-otp"),
        (7, 0x20, "provision-hw"),
        (7, 0x40, "provision"),
        (7, 0x80, "oem-cipher"),
    ];

    fn has(&self, name: &str) -> bool {
        Self::BITS
            .iter()
            .any(|&(byte, mask, n)| n == name && self.0[byte] & mask == mask)
    }

    pub fn names(&self) -> Vec<&'static str> {
        Self::BITS
            .iter()
            .filter(|&&(byte, mask, _)| self.0[byte] & mask == mask)
            .map(|&(_, _, n)| n)
            .collect()
    }

    /// What every flash needs: LBA reads and writes over the whole medium,
    /// and storage switching. Rockchip's stock usbplug lacks `read-lba`
    /// (its reads turn to filler past 32 MiB).
    pub fn missing_for_flashing(&self) -> Vec<&'static str> {
        ["direct-lba", "read-lba", "switch-storage"]
            .into_iter()
            .filter(|n| !self.has(n))
            .collect()
    }

    pub fn oem_cipher(&self) -> bool {
        self.has("oem-cipher")
    }

    pub fn provision_state(&self) -> bool {
        self.has("provision")
    }

    pub fn read_otp(&self) -> bool {
        self.has("read-otp")
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", hex::encode(self.0), self.names().join(", "))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LoaderError {
    /// The loader answered with a FAILED status.
    #[error("the loader refused command {code:#04x}")]
    Rejected { code: u8 },
    #[error("the device disconnected")]
    Disconnected,
    #[error("USB transfer timed out")]
    Timeout,
    #[error("USB error: {0}")]
    Usb(String),
    #[error("{0}")]
    Protocol(String),
}

impl LoaderError {
    /// Whether the device went away (or stopped answering), as it does when
    /// it resets.
    pub fn is_gone(&self) -> bool {
        matches!(self, LoaderError::Disconnected | LoaderError::Timeout)
            || matches!(self, LoaderError::Usb(_))
    }
}

pub type LoaderResult<T> = Result<T, LoaderError>;

/// Most sectors one LBA command moves (its count field is 16 bits).
pub const MAX_COMMAND_SECTORS: u64 = 0xFFFF;

/// An open rockusb device in loader mode. Every method is one command.
pub trait Loader {
    /// One line naming the device, for logs.
    fn describe(&self) -> String;
    /// The USB serial number (16 hex digits on a LeafKVM loader).
    fn serial(&self) -> Option<String>;
    fn capability(&mut self) -> LoaderResult<Capability>;
    fn switch_storage(&mut self, index: u8) -> LoaderResult<()>;
    /// The selected storage index.
    fn storage(&mut self) -> LoaderResult<u8>;
    /// Size of the selected medium, in sectors.
    fn sectors(&mut self) -> LoaderResult<u64>;
    /// Read `buf.len() / 512` sectors at `lba`.
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> LoaderResult<()>;
    /// Write whole sectors at `lba`.
    fn write(&mut self, lba: u64, data: &[u8]) -> LoaderResult<()>;
    /// Erase `count` sectors at `lba` (to 0xFF on NOR).
    fn erase(&mut self, lba: u64, count: u64) -> LoaderResult<()>;
    fn vendor_in(&mut self, cmd: Vendor, opcode: u8, buf: &mut [u8]) -> LoaderResult<()>;
    fn vendor_out(&mut self, cmd: Vendor, opcode: u8, data: &[u8]) -> LoaderResult<()>;
    /// Reset the board. The device drops off the bus; that is not an error.
    fn reset(&mut self, target: ResetTarget) -> LoaderResult<()>;
    /// Timeout of each command from now on.
    fn set_timeout(&mut self, timeout: Duration);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_bits() {
        // What the LeafKVM loader reported on unit 6f25 (on the NOR).
        let cap = Capability(hex_array("790b0000000000e0"));
        assert!(cap.missing_for_flashing().is_empty());
        assert!(cap.oem_cipher() && cap.provision_state() && cap.read_otp());
        assert!(cap.names().contains(&"com-log"));
        let stock = Capability([0x01, 0x02, 0, 0, 0, 0, 0, 0]);
        assert_eq!(stock.missing_for_flashing(), vec!["read-lba"]);
    }

    fn hex_array(s: &str) -> [u8; 8] {
        hex::decode(s).unwrap().try_into().unwrap()
    }

    #[test]
    fn burns_are_not_representable() {
        let all = [
            Vendor::OemCipher,
            Vendor::OemResult,
            Vendor::ProvisionState,
            Vendor::ReadOtp,
        ];
        for v in all {
            assert!(!(0xC3..=0xC5).contains(&v.code()), "{v:?}");
        }
    }
}
