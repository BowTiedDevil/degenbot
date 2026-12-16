//! TLS-free diagnostics for process exit and the panic hook's exit phase.
//!
//! libc runs thread-local destructors before the exit-function list, so an exit
//! hook runs after TLS-backed state may already be destroyed. This module owns
//! the one-way exit latch, panic-payload downcast, and the raw `write(2)` line
//! sink that are safe in that phase; it never allocates, locks, or touches TLS.

use std::sync::atomic::{AtomicBool, Ordering};

/// The prefix every exit-phase diagnostic line carries.
const PREFIX: &str = "[degenbot exit] ";

/// Set once the libc exit handler starts draining the exit chain.
static EXIT_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Marks the process as exiting; called only by the libc exit handler.
pub(crate) fn enter_exiting() {
    EXIT_IN_PROGRESS.store(true, Ordering::Release);
}

/// Whether the libc exit handler has started the exit-phase drain.
pub(crate) fn is_exiting() -> bool {
    EXIT_IN_PROGRESS.load(Ordering::Acquire)
}

/// The printable message carried by a panic payload, without allocating.
fn panic_payload(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("<non-string panic payload>")
}

/// Writes one plain `[degenbot exit]` line to stderr without allocation,
/// locking, or thread-local state.
///
/// Format arguments must be TLS-free and non-panicking (literals, primitive
/// numbers, `&str`, or a `Location`), because this runs after libc may have
/// destroyed the exiting thread's TLS values. Write errors are ignored.
pub fn write_line(args: core::fmt::Arguments<'_>) {
    write_prefixed_line(args);
}

/// Reports a panic observed after the exit handler entered the exit phase.
pub(crate) fn report_panic(info: &std::panic::PanicHookInfo<'_>) {
    let payload = panic_payload(info.payload());
    match info.location() {
        Some(location) => write_prefixed_line(format_args!("panic at {location}: {payload}")),
        None => write_prefixed_line(format_args!("panic: {payload}")),
    }
}

/// Reports a panicking exit hook and the teardown-continues outcome.
pub(crate) fn report_hook_panic(label: &'static str, payload: &(dyn std::any::Any + Send)) {
    let message = panic_payload(payload);
    write_prefixed_line(format_args!(
        "hook '{label}' panicked: {message}; teardown continues"
    ));
}

#[cfg(unix)]
fn write_prefixed_line(args: core::fmt::Arguments<'_>) {
    write_line_to(args, |bytes| {
        // SAFETY: `write` reads `bytes.len()` bytes from the live slice at a
        // valid pointer and writes them to fd 2.
        unsafe { sys::write(2, bytes.as_ptr().cast(), bytes.len()) }
    });
}

#[cfg(unix)]
fn write_line_to<F: FnMut(&[u8]) -> isize>(args: core::fmt::Arguments<'_>, write: F) {
    RawLine::new(write).finish(PREFIX, args);
}

#[cfg(unix)]
/// Fixed-capacity line formatter over an injectable byte writer.
struct RawLine<F: FnMut(&[u8]) -> isize> {
    buf: [u8; 256],
    len: usize,
    write: F,
}

#[cfg(unix)]
impl<F: FnMut(&[u8]) -> isize> RawLine<F> {
    fn new(write: F) -> Self {
        Self {
            buf: [0; 256],
            len: 0,
            write,
        }
    }

    fn flush(&mut self) {
        let mut offset = 0usize;
        while offset < self.len {
            let written = (self.write)(&self.buf[offset..self.len]);
            if written <= 0 {
                break;
            }
            let Ok(chunk) = usize::try_from(written) else {
                break;
            };
            offset += chunk;
        }
        self.len = 0;
    }

    fn finish(mut self, prefix: &str, args: core::fmt::Arguments<'_>) {
        let _ = core::fmt::Write::write_str(&mut self, prefix);
        let _ = core::fmt::write(&mut self, args);
        let _ = core::fmt::Write::write_str(&mut self, "\n");
        self.flush();
    }
}

#[cfg(unix)]
impl<F: FnMut(&[u8]) -> isize> core::fmt::Write for RawLine<F> {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        let mut bytes = text.as_bytes();
        while !bytes.is_empty() {
            let room = self.buf.len() - self.len;
            let take = bytes.len().min(room);
            self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
            self.len += take;
            bytes = &bytes[take..];
            if self.len == self.buf.len() {
                self.flush();
            }
        }
        Ok(())
    }
}

#[cfg(not(unix))]
fn write_prefixed_line(args: core::fmt::Arguments<'_>) {
    use std::io::Write as _;

    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(PREFIX.as_bytes());
    let _ = stderr.write_fmt(args);
    let _ = stderr.write_all(b"\n");
}

#[cfg(unix)]
mod sys {
    use core::ffi::c_int;

    unsafe extern "C" {
        /// Writes to a file descriptor; returns the byte count or `-1`.
        pub fn write(fd: c_int, buf: *const core::ffi::c_void, count: usize) -> isize;
    }
}

#[cfg(all(test, unix))]
#[expect(clippy::expect_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::{panic_payload, write_line_to, PREFIX};

    fn collected(args: core::fmt::Arguments<'_>, chunk: usize) -> String {
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        write_line_to(args, move |bytes| {
            let take = bytes.len().min(chunk);
            sink.lock()
                .expect("the capture")
                .extend_from_slice(&bytes[..take]);
            take.cast_signed()
        });
        let bytes = output.lock().expect("the capture").clone();
        String::from_utf8(bytes).expect("line output is utf8")
    }

    #[test]
    fn a_long_line_is_written_whole_and_newline_terminated() {
        let payload = "x".repeat(600);
        let text = collected(format_args!("{payload}"), usize::MAX);
        assert_eq!(text, format!("{PREFIX}{payload}\n"));
    }

    #[test]
    fn short_writes_are_retried_until_the_whole_line_lands() {
        let text = collected(format_args!("short-write-payload"), 7);
        assert_eq!(text, format!("{PREFIX}short-write-payload\n"));
    }

    #[test]
    fn a_failing_writer_stops_without_panicking_or_looping() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        write_line_to(format_args!("{}", "y".repeat(600)), move |_bytes| {
            counter.fetch_add(1, Ordering::Relaxed);
            -1
        });
        assert!(
            calls.load(Ordering::Relaxed) >= 1,
            "the writer was attempted before the failure stopped it"
        );
    }

    #[test]
    fn panic_payloads_downcast_without_allocation_fallback() {
        let literal: &(dyn std::any::Any + Send) = &"literal-payload";
        assert_eq!(panic_payload(literal), "literal-payload");
        let owned = String::from("owned-payload");
        let owned: &(dyn std::any::Any + Send) = &owned;
        assert_eq!(panic_payload(owned), "owned-payload");
        let other: &(dyn std::any::Any + Send) = &7_u32;
        assert_eq!(panic_payload(other), "<non-string panic payload>");
    }
}
