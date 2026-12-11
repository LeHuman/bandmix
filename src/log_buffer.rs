//! In-memory ring buffer for tracing events, consumed by the TUI log viewport.
//!
//! A [`BufferLayer`] can be registered alongside the existing file appender so
//! that log records are simultaneously written to disk and pushed into a shared
//! [`LogBuffer`]. The TUI reads the most recent lines from that buffer to render
//! a live, auto-tailing log panel without fighting the file writer.

use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

/// Maximum number of formatted log lines retained in memory.
///
/// The viewport only ever renders the tail that fits on screen, so this cap
/// keeps memory bounded while still holding enough scrollback for context.
const MAX_LINES: usize = 500;

/// Shared, thread-safe ring buffer of formatted log lines.
///
/// Cloning is cheap (it is an [`Arc`]); every clone points at the same buffer.
#[derive(Clone)]
pub struct LogBuffer {
    inner: Arc<Mutex<VecDeque<String>>>,
}

#[cfg(test)]
pub(crate) fn test_capture_guard() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::{Mutex, Once};

    static FLOOR: Once = Once::new();
    static LOCK: Mutex<()> = Mutex::new(());

    FLOOR.call_once(|| {
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        tracing::callsite::rebuild_interest_cache();
    });

    let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    tracing::callsite::rebuild_interest_cache();
    guard
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl LogBuffer {
    /// Create an empty buffer.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_LINES))),
        }
    }

    /// Append a line, evicting the oldest entry once the cap is reached.
    fn push(&self, line: String) {
        if let Ok(mut buf) = self.inner.lock() {
            if buf.len() == MAX_LINES {
                buf.pop_front();
            }
            buf.push_back(line);
        }
    }

    /// Return the most recent `count` lines, oldest-first.
    ///
    /// If fewer than `count` lines exist, all of them are returned. This is the
    /// primary read path used by the TUI to auto-tail the log panel.
    pub fn recent(&self, count: usize) -> Vec<String> {
        let buf = match self.inner.lock() {
            Ok(buf) => buf,
            Err(_) => return Vec::new(),
        };
        let start = buf.len().saturating_sub(count);
        buf.iter().skip(start).cloned().collect()
    }

    /// Total number of buffered lines.
    pub fn len(&self) -> usize {
        self.inner.lock().map(|b| b.len()).unwrap_or(0)
    }
}

/// A [`tracing`] layer that formats each event into a compact single line and
/// pushes it into a shared [`LogBuffer`].
pub struct BufferLayer {
    buffer: LogBuffer,
}

impl BufferLayer {
    /// Build a layer feeding the given buffer.
    pub fn new(buffer: LogBuffer) -> Self {
        Self { buffer }
    }
}

/// Collects an event's message and remaining fields into a single string.
struct MessageVisitor {
    message: String,
    fields: String,
}

impl MessageVisitor {
    fn new() -> Self {
        Self {
            message: String::new(),
            fields: String::new(),
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.fields, " {}={:?}", field.name(), value);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            let _ = write!(self.fields, " {}={}", field.name(), value);
        }
    }
}

impl<S> Layer<S> for BufferLayer
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();

        let mut visitor = MessageVisitor::new();
        event.record(&mut visitor);

        // Compact, TUI-friendly line: LEVEL target: message fields
        let mut line = String::with_capacity(
            visitor.message.len() + visitor.fields.len() + meta.target().len() + 16,
        );
        let _ = write!(
            line,
            "{} {}: {}",
            level_label(*meta.level()),
            meta.target(),
            visitor.message
        );
        line.push_str(&visitor.fields);

        self.buffer.push(line);
    }
}

/// Fixed-width, uppercase level tag for tidy column alignment in the viewport.
fn level_label(level: Level) -> &'static str {
    match level {
        Level::ERROR => "ERROR",
        Level::WARN => "WARN ",
        Level::INFO => "INFO ",
        Level::DEBUG => "DEBUG",
        Level::TRACE => "TRACE",
    }
}
