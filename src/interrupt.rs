//! Ctrl-C: quit at once, except in the middle of a write that would leave
//! the board unable to boot (the NOR's bootloader, a partition table),
//! where it waits for the write to finish.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static CRITICAL: AtomicUsize = AtomicUsize::new(0);
static PENDING: AtomicBool = AtomicBool::new(false);

/// Install the handler (once, at start-up).
pub fn install() {
    let _ = ctrlc::set_handler(|| {
        if CRITICAL.load(Ordering::SeqCst) > 0 {
            if !PENDING.swap(true, Ordering::SeqCst) {
                eprintln!(
                    "\nInterrupted: finishing the current write first, so the board stays bootable..."
                );
            }
        } else {
            eprintln!("\nInterrupted.");
            std::process::exit(130);
        }
    });
}

/// Run `f` with Ctrl-C deferred until it returns.
pub fn critical<T>(f: impl FnOnce() -> T) -> T {
    CRITICAL.fetch_add(1, Ordering::SeqCst);
    let out = f();
    if CRITICAL.fetch_sub(1, Ordering::SeqCst) == 1 && PENDING.load(Ordering::SeqCst) {
        eprintln!("Interrupted after the write.");
        std::process::exit(130);
    }
    out
}
