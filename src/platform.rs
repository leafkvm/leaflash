//! Platform notes the flows print.

/// Whether this is Linux under WSL (USB devices only through usbipd).
pub fn is_wsl() -> bool {
    cfg!(target_os = "linux")
        && std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|s| s.to_ascii_lowercase().contains("microsoft"))
}

/// What WSL needs for the board's USB devices to show up.
pub fn wsl_hint() -> String {
    "This is WSL: the board's USB devices reach Linux only through usbipd-win, and every mode \
     change (loader mode, the mask ROM) is a new device. In an administrator PowerShell, once: \
     `usbipd policy add --effect Allow --operation AutoBind --hardware-id 2207:110f`; then keep \
     `usbipd attach --wsl --auto-attach --busid <BUSID>` running while leaflash works (start \
     it once the board is in loader mode). Running leaflash.exe on Windows itself is simpler."
        .to_string()
}
