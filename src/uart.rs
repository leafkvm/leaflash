//! The debug UART (a CH340K, 115200 8N1): the board's reset lines, and its
//! Linux console.
//!
//! The board has a two-transistor circuit on DTR and RTS, like an ESP32's
//! auto-reset: RTS asserted alone pulls nRST low, DTR asserted alone pulls
//! IO0 low (the mask ROM strap), both or neither leave both high. So the
//! lines must never pass through "RTS alone" by accident.
//!
//! - On Unix both lines change in one `TIOCMSET`, and the port is opened
//!   without touching them (the kernel raises both on open: harmless).
//! - Windows has no atomic call; [`set_lines`] changes them in an order that
//!   never makes "RTS alone" unless that is the target.
//!
//! Opening a serial port can disturb the lines on some drivers, so leaflash
//! only opens the UART when it means to reset the board or use its console,
//! never while it is writing to the board.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

pub const CH340_VID: u16 = 0x1A86;
pub const CH340_PID: u16 = 0x7522;
#[cfg(windows)]
pub const BAUD: u32 = 115_200;

/// How long nRST is held low, and IO0 after it is released.
const RESET_HOLD: Duration = Duration::from_millis(100);
const STRAP_HOLD: Duration = Duration::from_millis(500);

/// Something that can reset the board through its reset lines.
pub trait ResetLines {
    /// Reset the board; with `maskrom`, hold the strap so the mask ROM
    /// waits for USB instead of booting.
    fn reset(&mut self, maskrom: bool) -> Result<()>;
}

/// The reset sequence, over a way to set both lines: (DTR, RTS) asserted.
pub fn reset_sequence(
    set: &mut dyn FnMut(bool, bool) -> Result<()>,
    sleep: &mut dyn FnMut(Duration),
    maskrom: bool,
) -> Result<()> {
    set(false, true)?;
    sleep(RESET_HOLD);
    if maskrom {
        set(true, false)?;
        sleep(STRAP_HOLD);
    }
    set(false, false)
}

#[cfg(any(windows, test))]
/// The order a non-atomic driver should change the lines in, to go from
/// `from` to `to` (each (DTR, RTS)) without passing through "RTS alone"
/// unless `to` is that. Returns the intermediate states, `to` last.
pub fn transition(from: (bool, bool), to: (bool, bool)) -> Vec<(bool, bool)> {
    if from == to {
        return vec![to];
    }
    if from.0 == to.0 || from.1 == to.1 {
        return vec![to];
    }
    // Both lines change: change one first, picking the intermediate state
    // that is not "RTS alone" (DTR off, RTS on), unless that is the target.
    let dtr_first = (to.0, from.1);
    let rts_first = (from.0, to.1);
    let rts_alone = (false, true);
    let mid = if dtr_first == rts_alone {
        rts_first
    } else {
        dtr_first
    };
    vec![mid, to]
}

/// The serial ports that look like the board's CH340K.
pub fn find_ports() -> Vec<PathBuf> {
    sys::find_ports()
}

/// The board's UART: `explicit` if given, else the one CH340K found.
pub fn pick_port(explicit: Option<&str>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(PathBuf::from(p));
    }
    let ports = find_ports();
    match ports.len() {
        0 => bail!(
            "no CH340 serial port found (the board's debug UART, USB {CH340_VID:04x}:{CH340_PID:04x}); \
             name it with --uart"
        ),
        1 => Ok(ports.into_iter().next().unwrap()),
        _ => bail!(
            "several CH340 serial ports found ({}); name the board's with --uart",
            ports
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// An open serial port.
pub struct Port {
    inner: sys::Port,
    path: PathBuf,
}

impl Port {
    /// Open `path` raw at 115200 8N1, leaving the modem lines as they are.
    pub fn open(path: &std::path::Path) -> Result<Port> {
        let inner = sys::Port::open(path).with_context(|| format!("opening {}", path.display()))?;
        Ok(Port {
            inner,
            path: path.to_path_buf(),
        })
    }

    /// Set DTR and RTS (true = asserted).
    pub fn set_lines(&mut self, dtr: bool, rts: bool) -> Result<()> {
        self.inner
            .set_lines(dtr, rts)
            .with_context(|| format!("setting the modem lines of {}", self.path.display()))
    }

    pub fn write_all(&mut self, data: &[u8]) -> Result<()> {
        self.inner
            .write_all(data)
            .with_context(|| format!("writing to {}", self.path.display()))
    }

    /// Read what arrives within `timeout` (possibly nothing).
    pub fn read(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize> {
        self.inner
            .read(buf, timeout)
            .with_context(|| format!("reading from {}", self.path.display()))
    }

    /// Drop what is waiting to be read.
    pub fn discard_input(&mut self) {
        let mut buf = [0u8; 4096];
        while matches!(self.read(&mut buf, Duration::from_millis(20)), Ok(n) if n > 0) {}
    }
}

impl ResetLines for Port {
    fn reset(&mut self, maskrom: bool) -> Result<()> {
        reset_sequence(
            &mut |dtr, rts| self.set_lines(dtr, rts),
            &mut std::thread::sleep,
            maskrom,
        )
    }
}

/// A logged-in shell on the board's Linux console.
///
/// Commands are framed by markers that `printf` prints (so the echoed
/// command line never matches), the end marker carrying the exit status.
pub struct Console {
    port: Port,
    buf: Vec<u8>,
}

impl Console {
    pub fn new(port: Port) -> Console {
        Console {
            port,
            buf: Vec::new(),
        }
    }

    fn pump(&mut self, timeout: Duration) -> Result<bool> {
        let mut chunk = [0u8; 4096];
        let n = self.port.read(&mut chunk, timeout)?;
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(n > 0)
    }

    /// Wait for `pattern` in the console output; consume up to its end.
    /// Returns which of the patterns matched.
    pub fn expect(&mut self, patterns: &[&str], timeout: Duration) -> Result<usize> {
        let deadline = Instant::now() + timeout;
        loop {
            let text = String::from_utf8_lossy(&self.buf).into_owned();
            let hit = patterns
                .iter()
                .enumerate()
                .filter_map(|(i, p)| text.find(p).map(|at| (at + p.len(), i)))
                .min();
            if let Some((end, i)) = hit {
                // `end` indexes the lossy text; map back conservatively.
                let consumed = text[..end].len().min(self.buf.len());
                self.buf.drain(..consumed);
                return Ok(i);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!(
                    "timed out waiting for {:?} on the console (last output: {:?})",
                    patterns,
                    tail(&text, 200)
                );
            }
            self.pump(left.min(Duration::from_millis(200)))?;
        }
    }

    fn send(&mut self, text: &str) -> Result<()> {
        self.port.write_all(text.as_bytes())
    }

    /// Get to a root shell: log in at a getty prompt (root, no password),
    /// or find a shell already running.
    pub fn login(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            self.buf.clear();
            self.port.discard_input();
            self.send("\r")?;
            let Ok(what) = self.expect(
                &["login: ", "assword: ", "# ", "$ "],
                Duration::from_secs(3),
            ) else {
                continue;
            };
            match what {
                0 => {
                    self.send("root\r")?;
                    match self.expect(&["assword: ", "# ", "login: "], Duration::from_secs(10)) {
                        Ok(0) => {
                            self.send("\r")?;
                            if self
                                .expect(&["# ", "incorrect"], Duration::from_secs(10))
                                .ok()
                                != Some(0)
                            {
                                continue;
                            }
                        }
                        Ok(1) => {}
                        _ => continue,
                    }
                }
                1 => {
                    // A stale password prompt: let it fail and start over.
                    self.send("\r")?;
                    continue;
                }
                _ => {}
            }
            if self.probe()? {
                self.run("stty -echo; dmesg -n 1", Duration::from_secs(5))?;
                return Ok(());
            }
        }
        bail!(
            "could not log in on the console within {} s",
            timeout.as_secs()
        )
    }

    fn token() -> String {
        format!("{:08x}", fastrand::u32(..))
    }

    /// Whether a shell runs commands now.
    fn probe(&mut self) -> Result<bool> {
        let tok = Self::token();
        self.send(&format!("printf '%s_%s\\n' LKP {tok}\r"))?;
        Ok(self
            .expect(&[&format!("LKP_{tok}")], Duration::from_secs(2))
            .is_ok())
    }

    /// Run `cmd` in the logged-in shell; returns its output and exit status.
    pub fn run(&mut self, cmd: &str, timeout: Duration) -> Result<(String, i32)> {
        let tok = Self::token();
        self.buf.clear();
        self.port.discard_input();
        self.send(&format!(
            "printf '%s_%s\\n' LKB {tok}; {{ {cmd}\n}} </dev/null; printf '\\n%s_%s_%d\\n' LKE {tok} $?\r"
        ))?;
        self.expect(
            &[&format!("LKB_{tok}\n"), &format!("LKB_{tok}\r\n")],
            timeout.min(Duration::from_secs(10)),
        )?;
        let end = format!("LKE_{tok}_");
        let deadline = Instant::now() + timeout;
        loop {
            let text = String::from_utf8_lossy(&self.buf).into_owned();
            if let Some(at) = text.find(&end) {
                let rest = &text[at + end.len()..];
                if let Some(nl) = rest.find(['\r', '\n']) {
                    let status: i32 = rest[..nl].trim().parse().unwrap_or(-1);
                    let output = clean(&text[..at]);
                    let consumed = (at + end.len() + nl).min(self.buf.len());
                    self.buf.drain(..consumed);
                    return Ok((output, status));
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                bail!("timed out running {cmd:?} on the console");
            }
            self.pump(left.min(Duration::from_millis(200)))?;
        }
    }

    /// Send a command without waiting for it to finish (one that reboots).
    pub fn fire(&mut self, cmd: &str) -> Result<()> {
        self.send(&format!("{cmd}\r"))
    }
}

/// Command output: CRLF to LF, ANSI escapes and kernel log lines dropped.
fn clean(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "");
    let mut out = Vec::new();
    for line in text.split('\n') {
        let line = strip_ansi(line);
        let t = line.trim_start();
        let kernel = t.starts_with('[')
            && t[1..].trim_start().split(']').next().is_some_and(|ts| {
                ts.contains('.') && ts.chars().all(|c| c.is_ascii_digit() || c == '.')
            });
        if !kernel {
            out.push(line);
        }
    }
    out.join("\n").trim_end_matches('\n').to_string()
}

fn strip_ansi(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn tail(text: &str, n: usize) -> &str {
    let start = text.len().saturating_sub(n);
    let mut start = start;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// The board's software way into the mask ROM, for boards whose reset
/// lines do nothing: set the boot-mode register to "BootROM download" and
/// pull the CRU global soft reset (rv1126b-spl-rs `rockchip/hal/src/reset.rs`).
pub const MASKROM_DEVMEM: &str =
    "sync; devmem 0x20130220 32 0xEF08A53C; devmem 0x20000C08 32 0xfdb9";

#[cfg(unix)]
mod sys {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    pub struct Port {
        fd: libc::c_int,
    }

    impl Drop for Port {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.fd);
            }
        }
    }

    impl Port {
        pub fn open(path: &Path) -> io::Result<Port> {
            let c = CString::new(path.as_os_str().as_bytes())
                .map_err(|_| io::Error::other("NUL in the path"))?;
            let fd = unsafe {
                libc::open(
                    c.as_ptr(),
                    libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let port = Port { fd };
            unsafe {
                let mut t: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(fd, &mut t) != 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::cfmakeraw(&mut t);
                // No HUPCL: closing must not drop the lines either.
                t.c_cflag = (t.c_cflag
                    & !(libc::CSIZE | libc::PARENB | libc::CSTOPB | libc::HUPCL | libc::CRTSCTS))
                    | libc::CS8
                    | libc::CREAD
                    | libc::CLOCAL;
                t.c_iflag &= !(libc::IXON | libc::IXOFF | libc::IXANY);
                t.c_cc[libc::VMIN] = 0;
                t.c_cc[libc::VTIME] = 0;
                libc::cfsetispeed(&mut t, libc::B115200);
                libc::cfsetospeed(&mut t, libc::B115200);
                if libc::tcsetattr(fd, libc::TCSANOW, &t) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(port)
        }

        pub fn set_lines(&mut self, dtr: bool, rts: bool) -> io::Result<()> {
            let bits: libc::c_int =
                (if dtr { libc::TIOCM_DTR } else { 0 }) | (if rts { libc::TIOCM_RTS } else { 0 });
            if unsafe { libc::ioctl(self.fd, libc::TIOCMSET, &bits) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn write_all(&mut self, mut data: &[u8]) -> io::Result<()> {
            while !data.is_empty() {
                self.wait(libc::POLLOUT, Duration::from_secs(5))?;
                let n = unsafe { libc::write(self.fd, data.as_ptr().cast(), data.len()) };
                if n < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() == io::ErrorKind::WouldBlock {
                        continue;
                    }
                    return Err(e);
                }
                data = &data[n as usize..];
            }
            Ok(())
        }

        fn wait(&self, events: libc::c_short, timeout: Duration) -> io::Result<bool> {
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events,
                revents: 0,
            };
            let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
            let r = unsafe { libc::poll(&mut pfd, 1, ms) };
            if r < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(r > 0)
        }

        pub fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
            if !self.wait(libc::POLLIN, timeout)? {
                return Ok(0);
            }
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    return Ok(0);
                }
                return Err(e);
            }
            Ok(n as usize)
        }
    }

    /// CH340 ports: Linux sysfs (tty devices whose USB parent is 1a86:7522),
    /// macOS by name.
    pub fn find_ports() -> Vec<PathBuf> {
        let mut out = Vec::new();
        #[cfg(target_os = "linux")]
        if let Ok(entries) = std::fs::read_dir("/sys/class/tty") {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.starts_with("ttyUSB") && !name.starts_with("ttyACM") {
                    continue;
                }
                let Ok(mut dir) = std::fs::canonicalize(e.path().join("device")) else {
                    continue;
                };
                for _ in 0..6 {
                    let id = |f: &str| {
                        std::fs::read_to_string(dir.join(f))
                            .ok()
                            .and_then(|s| u16::from_str_radix(s.trim(), 16).ok())
                    };
                    if let (Some(v), Some(p)) = (id("idVendor"), id("idProduct")) {
                        if v == super::CH340_VID && p == super::CH340_PID {
                            out.push(PathBuf::from("/dev").join(&name));
                        }
                        break;
                    }
                    if !dir.pop() {
                        break;
                    }
                }
            }
        }
        #[cfg(target_os = "macos")]
        if let Ok(entries) = std::fs::read_dir("/dev") {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("cu.wchusbserial") || name.starts_with("cu.usbserial") {
                    out.push(e.path());
                }
            }
        }
        out.sort();
        out
    }
}

#[cfg(windows)]
mod sys {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use windows_sys::Win32::Devices::Communication::{
        CLRDTR, CLRRTS, COMMTIMEOUTS, DCB, EscapeCommFunction, GetCommState, PURGE_RXCLEAR,
        PurgeComm, SETDTR, SETRTS, SetCommState, SetCommTimeouts,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING, ReadFile, WriteFile,
    };

    pub struct Port {
        handle: HANDLE,
        /// The lines as last set ((DTR, RTS) asserted).
        lines: (bool, bool),
    }

    impl Drop for Port {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }

    // DCB bitfield: fDtrControl is bits 4..6, fRtsControl bits 12..14.
    const DTR_SHIFT: u32 = 4;
    const RTS_SHIFT: u32 = 12;

    impl Port {
        pub fn open(path: &Path) -> io::Result<Port> {
            let mut name = path.as_os_str().to_os_string();
            if !name.to_string_lossy().starts_with(r"\\.\") {
                let mut full = std::ffi::OsString::from(r"\\.\");
                full.push(&name);
                name = full;
            }
            let wide: Vec<u16> = name.encode_wide().chain(Some(0)).collect();
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut port = Port {
                handle,
                lines: (false, false),
            };
            unsafe {
                let mut dcb: DCB = std::mem::zeroed();
                dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
                if GetCommState(handle, &mut dcb) == 0 {
                    return Err(io::Error::last_os_error());
                }
                // Keep whatever state the lines are in (DTR/RTS control
                // "enable" or "disable" as the driver has them), but no flow
                // control, 115200 8N1 binary.
                let dtr_on = (dcb._bitfield >> DTR_SHIFT) & 3 == 1;
                let rts_on = (dcb._bitfield >> RTS_SHIFT) & 3 == 1;
                port.lines = (dtr_on, rts_on);
                dcb.BaudRate = super::BAUD;
                dcb.ByteSize = 8;
                dcb.Parity = 0;
                dcb.StopBits = 0;
                // fBinary (bit 0) on; parity, CTS/DSR flow, DSR sensitivity,
                // XON/XOFF, error char, null stripping and abort-on-error off.
                let keep = (3 << DTR_SHIFT) | (3 << RTS_SHIFT);
                dcb._bitfield = (dcb._bitfield & keep) | 1;
                if SetCommState(handle, &dcb) == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(port)
        }

        fn escape(&self, f: u32) -> io::Result<()> {
            if unsafe { EscapeCommFunction(self.handle, f) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn set_lines(&mut self, dtr: bool, rts: bool) -> io::Result<()> {
            for (d, r) in super::transition(self.lines, (dtr, rts)) {
                if d != self.lines.0 {
                    self.escape(if d { SETDTR } else { CLRDTR })?;
                    self.lines.0 = d;
                }
                if r != self.lines.1 {
                    self.escape(if r { SETRTS } else { CLRRTS })?;
                    self.lines.1 = r;
                }
            }
            Ok(())
        }

        fn timeouts(&self, read_ms: u32) -> io::Result<()> {
            let t = COMMTIMEOUTS {
                ReadIntervalTimeout: if read_ms == 0 { u32::MAX } else { 20 },
                ReadTotalTimeoutMultiplier: 0,
                ReadTotalTimeoutConstant: read_ms,
                WriteTotalTimeoutMultiplier: 0,
                WriteTotalTimeoutConstant: 5000,
            };
            if unsafe { SetCommTimeouts(self.handle, &t) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn write_all(&mut self, mut data: &[u8]) -> io::Result<()> {
            self.timeouts(100)?;
            while !data.is_empty() {
                let mut n = 0u32;
                if unsafe {
                    WriteFile(
                        self.handle,
                        data.as_ptr(),
                        data.len() as u32,
                        &mut n,
                        std::ptr::null_mut(),
                    )
                } == 0
                {
                    return Err(io::Error::last_os_error());
                }
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "write timed out"));
                }
                data = &data[n as usize..];
            }
            Ok(())
        }

        pub fn read(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
            self.timeouts(timeout.as_millis().clamp(1, u32::MAX as u128) as u32)?;
            let mut n = 0u32;
            if unsafe {
                ReadFile(
                    self.handle,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut n,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(n as usize)
        }

        #[allow(dead_code)]
        pub fn purge(&mut self) {
            unsafe {
                PurgeComm(self.handle, PURGE_RXCLEAR);
            }
        }
    }

    /// COM ports of CH340 devices, from the registry's Ports class.
    pub fn find_ports() -> Vec<PathBuf> {
        use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
            DICS_FLAG_GLOBAL, DIGCF_PRESENT, DIREG_DEV, GUID_DEVCLASS_PORTS, SP_DEVINFO_DATA,
            SPDRP_HARDWAREID, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
            SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyW, SetupDiOpenDevRegKey,
        };
        use windows_sys::Win32::System::Registry::{KEY_READ, RegCloseKey, RegQueryValueExW};

        let mut out = Vec::new();
        unsafe {
            let set = SetupDiGetClassDevsW(
                &GUID_DEVCLASS_PORTS,
                std::ptr::null(),
                std::ptr::null_mut(),
                DIGCF_PRESENT,
            );
            if set as isize == -1 {
                return out;
            }
            let mut i = 0;
            loop {
                let mut data: SP_DEVINFO_DATA = std::mem::zeroed();
                data.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
                if SetupDiEnumDeviceInfo(set, i, &mut data) == 0 {
                    break;
                }
                i += 1;
                let mut hwid = [0u16; 512];
                if SetupDiGetDeviceRegistryPropertyW(
                    set,
                    &data,
                    SPDRP_HARDWAREID,
                    std::ptr::null_mut(),
                    hwid.as_mut_ptr().cast(),
                    (hwid.len() * 2) as u32,
                    std::ptr::null_mut(),
                ) == 0
                {
                    continue;
                }
                let hwid = String::from_utf16_lossy(&hwid).to_ascii_uppercase();
                let want = format!("VID_{:04X}&PID_{:04X}", super::CH340_VID, super::CH340_PID);
                if !hwid.contains(&want) {
                    continue;
                }
                let key =
                    SetupDiOpenDevRegKey(set, &data, DICS_FLAG_GLOBAL, 0, DIREG_DEV, KEY_READ);
                if key as isize == -1 {
                    continue;
                }
                let name: Vec<u16> = "PortName".encode_utf16().chain(Some(0)).collect();
                let mut value = [0u16; 64];
                let mut len = (value.len() * 2) as u32;
                let ok = RegQueryValueExW(
                    key,
                    name.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    value.as_mut_ptr().cast(),
                    &mut len,
                ) == 0;
                RegCloseKey(key);
                if ok {
                    let s = String::from_utf16_lossy(&value[..(len as usize / 2)]);
                    let s = s.trim_end_matches('\0');
                    if !s.is_empty() {
                        out.push(PathBuf::from(s));
                    }
                }
            }
            SetupDiDestroyDeviceInfoList(set);
        }
        out.sort();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_line_sequences() {
        let mut states = Vec::new();
        let mut sleeps = Vec::new();
        reset_sequence(
            &mut |d, r| {
                states.push((d, r));
                Ok(())
            },
            &mut |t| sleeps.push(t),
            true,
        )
        .unwrap();
        assert_eq!(states, vec![(false, true), (true, false), (false, false)]);
        assert_eq!(sleeps, vec![RESET_HOLD, STRAP_HOLD]);
        states.clear();
        reset_sequence(
            &mut |d, r| {
                states.push((d, r));
                Ok(())
            },
            &mut |_| {},
            false,
        )
        .unwrap();
        assert_eq!(states, vec![(false, true), (false, false)]);
    }

    #[test]
    fn non_atomic_transitions_avoid_rts_alone() {
        let rts_alone = (false, true);
        let all = [(false, false), (false, true), (true, false), (true, true)];
        for from in all {
            for to in all {
                let steps = transition(from, to);
                assert_eq!(*steps.last().unwrap(), to);
                // Each step changes one line at most.
                let mut at = from;
                for &s in &steps {
                    assert!(
                        (s.0 != at.0) as u8 + (s.1 != at.1) as u8 <= 1,
                        "{from:?}->{to:?}"
                    );
                    at = s;
                }
                if to != rts_alone {
                    assert!(!steps.contains(&rts_alone), "{from:?} -> {to:?}: {steps:?}");
                }
            }
        }
        // Reset to strap: through "both", never "neither then RTS".
        assert_eq!(
            transition((false, true), (true, false)),
            vec![(true, true), (true, false)]
        );
    }

    #[test]
    fn console_output_cleanup() {
        let raw = "line one\r\n[   12.345678] kernel noise\r\n\x1b[1mbold\x1b[0m\r\n";
        assert_eq!(clean(raw), "line one\nbold");
        assert_eq!(clean("[x] not kernel\n"), "[x] not kernel");
    }
}
