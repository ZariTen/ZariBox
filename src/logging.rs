//! Human-oriented log lines (`[zaribox] ...`, `  error ...`).

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) const RED: &str = "\x1b[0;31m";
pub(crate) const GRN: &str = "\x1b[0;32m";
pub(crate) const YLW: &str = "\x1b[0;33m";
pub(crate) const BLU: &str = "\x1b[0;34m";
const BOLD: &str = "\x1b[1m";
const RST: &str = "\x1b[0m";

static COLOR_ENABLED: AtomicBool = AtomicBool::new(true);
/// Live step lines during a human CLI run. Off for `--json`, MCP, and tests.
static PROGRESS_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn set_color_enabled(enabled: bool) {
    COLOR_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn set_progress_enabled(enabled: bool) {
    PROGRESS_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Whether human output should include ANSI colors on stdout.
pub fn stdout_color() -> bool {
    COLOR_ENABLED.load(Ordering::Relaxed) && std::io::stdout().is_terminal()
}

fn stderr_color() -> bool {
    COLOR_ENABLED.load(Ordering::Relaxed) && std::io::stderr().is_terminal()
}

/// `text` in bold `color` when `colorize` is set, otherwise unchanged.
pub(crate) fn paint(color: &str, text: &str, colorize: bool) -> String {
    if colorize {
        format!("{color}{BOLD}{text}{RST}")
    } else {
        text.to_string()
    }
}

fn line(color: &str, label: &str, message: &str, colorize: bool) -> String {
    format!("{} {message}", paint(color, label, colorize))
}

/// Write one line, ignoring a closed stream (e.g. `zaribox list | head`).
fn write_line(mut out: impl Write, text: &str) {
    let _ = writeln!(out, "{text}");
    let _ = out.flush();
}

pub fn log(message: &str) {
    print(&line(BLU, "[zaribox]", message, stdout_color()));
}

pub fn ok(message: &str) {
    print(&line(GRN, "  ok", message, stdout_color()));
}

pub fn warn(message: &str) {
    print(&line(YLW, "  warn", message, stdout_color()));
}

/// Same as [`warn`], but on stderr so it cannot corrupt captured command output.
pub fn warn_stderr(message: &str) {
    write_line(
        std::io::stderr().lock(),
        &line(YLW, "  warn", message, stderr_color()),
    );
}

/// A step the user is waiting on. No-op unless [`set_progress_enabled`] was called.
/// Written to stderr so a redirected summary stays machine-free of progress noise.
pub fn progress(message: &str) {
    if PROGRESS_ENABLED.load(Ordering::Relaxed) {
        write_line(
            std::io::stderr().lock(),
            &line(BLU, "[zaribox]", message, stderr_color()),
        );
    }
}

pub fn err(message: &str) {
    // Flush pending stdout first so the error lands after it in a shared terminal.
    let _ = std::io::stdout().flush();
    write_line(
        std::io::stderr().lock(),
        &line(RED, "  error", message, stderr_color()),
    );
}

/// Print a line to stdout, ignoring a closed stdout.
pub fn print(text: &str) {
    write_line(std::io::stdout().lock(), text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paint_and_line_format() {
        assert_eq!(paint(RED, "x", false), "x");
        assert_eq!(paint(RED, "x", true), "\x1b[0;31m\x1b[1mx\x1b[0m");
        assert_eq!(line(GRN, "  ok", "done", false), "  ok done");
    }
}
