//! What the board's OTP says about it, as its loader reports it: the
//! hardware-version word and the device-key state (custom command 0xC2,
//! read-only), and the serial number the device id is made of.
//!
//! leaflash only ever reads this. The commands that burn the OTP (0xC3,
//! 0xC4, 0xC5) are not even expressible through [`crate::board::Vendor`].

use std::fmt;

/// The hardware-version word: OEM-NS OTP bytes 0..4 (rv1126b-spl-rs
/// `boards/leafkvm/src/board/hwver.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwVersion {
    /// Product series; 0 = LeafKVM.
    pub product: u8,
    pub major: u8,
    pub minor: u8,
}

impl HwVersion {
    /// Decode the word; None when its CRC-8 does not hold (an unprovisioned,
    /// all-zero word included).
    pub fn decode(word: [u8; 4]) -> Option<HwVersion> {
        let [product, major, minor, crc] = word;
        (crc8(&word[..3]) == crc).then_some(HwVersion {
            product,
            major,
            minor,
        })
    }

    #[cfg(test)]
    pub fn encode(&self) -> [u8; 4] {
        let head = [self.product, self.major, self.minor];
        [self.product, self.major, self.minor, crc8(&head)]
    }

    /// The board as firmware labels name it (`0002`).
    pub fn label_board(&self) -> String {
        format!("{:02x}{:02x}", self.product, self.major)
    }
}

impl fmt::Display for HwVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.product, self.major, self.minor)
    }
}

/// CRC-8, polynomial 0x07, initial value 0xFF, unreflected.
fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0xFFu8;
    for &byte in data {
        crc ^= byte;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// The device-key slot (OEM key 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyState {
    Blank,
    Written,
    Locked,
    PartlyLocked,
    Masked,
    Unknown(u8),
}

impl KeyState {
    fn from_code(code: u8) -> KeyState {
        match code {
            0 => KeyState::Blank,
            1 => KeyState::Written,
            2 => KeyState::Locked,
            3 => KeyState::PartlyLocked,
            4 => KeyState::Masked,
            other => KeyState::Unknown(other),
        }
    }

    /// Whether the key can answer the prod server's challenge.
    pub fn usable(self) -> bool {
        matches!(self, KeyState::Written | KeyState::Locked)
    }
}

impl fmt::Display for KeyState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyState::Blank => f.write_str("blank"),
            KeyState::Written => f.write_str("written"),
            KeyState::Locked => f.write_str("written, locked"),
            KeyState::PartlyLocked => f.write_str("partly locked"),
            KeyState::Masked => f.write_str("masked"),
            KeyState::Unknown(c) => write!(f, "unknown ({c:#04x})"),
        }
    }
}

/// The loader's answer to 0xC2 (rv1126b-spl-rs `boot/provision.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProvisionState {
    pub word: [u8; 4],
    pub key: KeyState,
    /// The OTP protection-map marker: Some(valid), None if unreadable.
    pub marker: Option<bool>,
    /// Whether this boot would accept OTP burns (a MaskROM USB boot).
    pub burn_allowed: bool,
}

impl ProvisionState {
    pub fn parse(reply: &[u8; 16]) -> ProvisionState {
        ProvisionState {
            word: reply[..4].try_into().unwrap(),
            key: KeyState::from_code(reply[4]),
            marker: match reply[5] {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            },
            burn_allowed: reply[6] == 1,
        }
    }

    pub fn hw_version(&self) -> Option<HwVersion> {
        HwVersion::decode(self.word)
    }

    /// Provisioned for the prod server: a valid hardware word and a key.
    pub fn provisioned(&self) -> bool {
        self.hw_version().is_some() && self.key.usable()
    }
}

/// The serial number a LeafKVM loader derives from the SoC's unique id
/// (U-Boot's `usbplug_serialno()`): two CRC32s without the complements,
/// over the odd and the even bytes, as 16 hex digits.
pub fn serial_from_uuid(uuid: &[u8; 16]) -> String {
    let odd: Vec<u8> = (0..8).map(|i| uuid[2 * i + 1]).collect();
    let even: Vec<u8> = (0..8).map(|i| uuid[2 * i]).collect();
    let low = crc32_no_comp(0, &odd);
    let high = crc32_no_comp(low, &even);
    format!("{:016x}", (u64::from(high) << 32) | u64::from(low))
}

fn crc32_no_comp(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// Whether `s` is a loader serial number: 16 lowercase hex digits.
pub fn is_serial(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The id the prod server (and the running system's USB gadget) knows a
/// board by: the serial number written twice.
pub fn device_id(serial: &str) -> String {
    serial.repeat(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hw_word() {
        let v = HwVersion {
            product: 0,
            major: 2,
            minor: 5,
        };
        let word = v.encode();
        assert_eq!(HwVersion::decode(word), Some(v));
        assert_eq!(v.label_board(), "0002");
        assert_eq!(v.to_string(), "0.2.5");
        let mut bad = word;
        bad[2] = 6;
        assert_eq!(HwVersion::decode(bad), None);
        assert_eq!(HwVersion::decode([0; 4]), None);
        // CRC-8/0x07/0xFF check value ("123456789" gives 0xFB).
        assert_eq!(crc8(b"123456789"), 0xFB);
    }

    #[test]
    fn state() {
        let mut reply = [0u8; 16];
        reply[..4].copy_from_slice(
            &HwVersion {
                product: 0,
                major: 2,
                minor: 5,
            }
            .encode(),
        );
        reply[4] = 2;
        reply[5] = 1;
        let s = ProvisionState::parse(&reply);
        assert_eq!(s.key, KeyState::Locked);
        assert_eq!(s.marker, Some(true));
        assert!(!s.burn_allowed);
        assert!(s.provisioned());
        let blank = ProvisionState::parse(&[0u8; 16]);
        assert_eq!(blank.key, KeyState::Blank);
        assert!(!blank.provisioned());
        reply[4] = 0xff;
        reply[5] = 0xff;
        reply[6] = 1;
        let s = ProvisionState::parse(&reply);
        assert_eq!(s.key, KeyState::Unknown(0xff));
        assert_eq!(s.marker, None);
        assert!(s.burn_allowed);
        assert!(!s.provisioned());
    }

    #[test]
    fn serials() {
        // U-Boot's crc32_no_comp(0, "123456789") is the raw reflected CRC.
        assert_eq!(crc32_no_comp(0, b"123456789"), 0x2DFD_2D88);
        let serial = serial_from_uuid(&[0u8; 16]);
        assert_eq!(serial, "0000000000000000");
        let serial = serial_from_uuid(&core::array::from_fn(|i| i as u8));
        assert!(is_serial(&serial));
        assert_eq!(
            device_id("6f25ff11801f507f"),
            "6f25ff11801f507f6f25ff11801f507f"
        );
        assert!(!is_serial("6F25FF11801F507F"));
        assert!(!is_serial("6f25"));
    }
}
