//! How a flow tells the user what it is doing: step lines and progress
//! bars. The CLI prints them; the TUI renders them; tests record them.

#[cfg(test)]
use std::sync::Mutex;
use std::time::Instant;

use indicatif::{ProgressBar, ProgressStyle};

pub trait Report {
    /// One line of what is happening.
    fn stage(&self, msg: &str);
    /// Start a progress bar over `total` units (bytes, unless said otherwise).
    fn progress_begin(&self, total: u64, msg: &str) -> Box<dyn ProgressHandle>;
}

pub trait ProgressHandle {
    fn inc(&mut self, delta: u64);
    fn finish(self: Box<Self>);
}

/// Prints to the terminal, with indicatif progress bars.
pub struct Cli;

impl Report for Cli {
    fn stage(&self, msg: &str) {
        println!("{msg}");
    }

    fn progress_begin(&self, total: u64, msg: &str) -> Box<dyn ProgressHandle> {
        let bar = ProgressBar::new(total);
        bar.set_style(
            ProgressStyle::with_template(
                "  {msg} [{bar:30.cyan/blue}] {bytes}/{total_bytes} {bytes_per_sec} ({eta})",
            )
            .unwrap()
            .progress_chars("=>-"),
        );
        bar.set_message(msg.to_string());
        Box::new(CliProgress {
            bar,
            msg: msg.to_string(),
            total,
            start: Instant::now(),
        })
    }
}

struct CliProgress {
    bar: ProgressBar,
    msg: String,
    total: u64,
    start: Instant,
}

impl ProgressHandle for CliProgress {
    fn inc(&mut self, delta: u64) {
        self.bar.inc(delta);
    }

    fn finish(self: Box<Self>) {
        self.bar.finish_and_clear();
        let secs = self.start.elapsed().as_secs_f64();
        let mut line = format!("  {}: {}", self.msg, crate::layout::Size(self.total));
        if secs > 0.2 {
            line += &format!(
                " in {secs:.1} s ({:.1} MiB/s)",
                self.total as f64 / secs / 1048576.0
            );
        }
        println!("{line}");
    }
}

/// Says nothing.
pub struct Quiet;

impl Report for Quiet {
    fn stage(&self, _msg: &str) {}

    fn progress_begin(&self, _total: u64, _msg: &str) -> Box<dyn ProgressHandle> {
        Box::new(NoProgress)
    }
}

/// Records every line, for tests (and drops progress).
#[cfg(test)]
#[derive(Default)]
pub struct Recorder {
    pub lines: Mutex<Vec<String>>,
}

#[cfg(test)]
impl Recorder {
    pub fn text(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }
}

#[cfg(test)]
impl Report for Recorder {
    fn stage(&self, msg: &str) {
        self.lines.lock().unwrap().push(msg.to_string());
    }

    fn progress_begin(&self, _total: u64, msg: &str) -> Box<dyn ProgressHandle> {
        self.lines.lock().unwrap().push(format!("[{msg}]"));
        Box::new(NoProgress)
    }
}

struct NoProgress;

impl ProgressHandle for NoProgress {
    fn inc(&mut self, _delta: u64) {}
    fn finish(self: Box<Self>) {}
}
