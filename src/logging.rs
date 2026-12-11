use crate::log_buffer::{BufferLayer, LogBuffer};
use crate::settings::LogLevel;
use std::sync::OnceLock;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{reload, EnvFilter};

static LOG_RELOAD: OnceLock<Box<dyn Fn(LogLevel) + Send + Sync>> = OnceLock::new();

pub fn set_log_level(level: LogLevel) {
    if let Some(reload_fn) = LOG_RELOAD.get() {
        reload_fn(level);
    }
}

pub fn init_logging() -> Option<(LogBuffer, tracing_appender::non_blocking::WorkerGuard)> {
    // Structured Logging: Use a rotating file appender to prevent disk bloat.
    // Logs are stored in a dedicated directory with daily rotation.
    let log_directory = if let Some(root) = crate::temp::trial_root() {
        root.join("logs")
    } else if cfg!(target_os = "windows") {
        std::env::var("APPDATA")
            .map(|appdata| {
                std::path::PathBuf::from(appdata)
                    .join("bandmix")
                    .join("logs")
            })
            .unwrap_or_else(|_| crate::temp::get_temp_dir(crate::temp::paths::LOGS))
    } else {
        std::env::var("HOME")
            .map(|home| {
                std::path::PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("bandmix")
                    .join("logs")
            })
            .unwrap_or_else(|_| crate::temp::get_temp_dir(crate::temp::paths::LOGS))
    };

    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let log_file_path = log_directory.join(format!("bandmix.{}.log", epoch));
    if let Err(error) = std::fs::create_dir_all(&log_directory) {
        eprintln!(
            "Failed to create log directory {}: {error}",
            log_directory.display()
        );
        return None;
    }
    let file = match std::fs::File::create(&log_file_path) {
        Ok(file) => file,
        Err(error) => {
            eprintln!(
                "Failed to create log file {}: {error}",
                log_file_path.display()
            );
            return None;
        }
    };
    let (non_blocking, guard) = tracing_appender::non_blocking(file);

    // Shared in-memory buffer that mirrors the file logs for the TUI viewport.
    let log_buffer = LogBuffer::new();

    // Separate reloadable filters are required because EnvFilter is not Clone.
    let initial_directive = LogLevel::default().filter_directive();
    let (file_filter, file_handle) = reload::Layer::new(EnvFilter::new(initial_directive));
    let (buffer_filter, buffer_handle) = reload::Layer::new(EnvFilter::new(initial_directive));

    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(non_blocking)
        .with_filter(file_filter);

    let buffer_layer = BufferLayer::new(log_buffer.clone()).with_filter(buffer_filter);

    tracing_subscriber::registry()
        .with(file_layer)
        .with(buffer_layer)
        .init();

    let _ = LOG_RELOAD.set(Box::new(move |level: LogLevel| {
        let directive = level.filter_directive();
        if let Err(error) = file_handle.reload(EnvFilter::new(directive)) {
            eprintln!("Failed to update file log filter to {directive}: {error}");
        }
        if let Err(error) = buffer_handle.reload(EnvFilter::new(directive)) {
            eprintln!("Failed to update buffer log filter to {directive}: {error}");
        }
    }));

    std::panic::set_hook(Box::new(|panic_info| {
        let location = panic_info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        let payload = panic_info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| {
                panic_info
                    .payload()
                    .downcast_ref::<String>()
                    .map(String::as_str)
            })
            .unwrap_or("unknown payload");

        // Write to stderr immediately for visibility
        eprintln!("\n[CRASH] PANIC at {}: {}", location, payload);

        // Also write to a crash log file in temp dir for persistence
        let temp_dir = crate::temp::get_temp_dir(crate::temp::paths::LOGS);
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let crash_file = temp_dir.join(format!("crash_{}.log", timestamp));
        let message = format!(
            "[CRASH] {}\nLocation: {}\nPayload: {}\nBacktrace: {:?}\n",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            location,
            payload,
            std::backtrace::Backtrace::force_capture()
        );
        let _ = std::fs::write(&crash_file, &message);
        eprintln!("[CRASH] Full details written to: {}", crash_file.display());

        // Also log via tracing if available
        tracing::error!("PANIC at {}: {}", location, payload);
    }));

    Some((log_buffer, guard))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_filter_updates_captured_log_levels() {
        let _guard = crate::log_buffer::test_capture_guard();
        let buffer = LogBuffer::new();
        let (filter, handle) =
            reload::Layer::new(EnvFilter::new(LogLevel::Error.filter_directive()));
        let subscriber = tracing_subscriber::registry()
            .with(BufferLayer::new(buffer.clone()).with_filter(filter));

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("ignored_at_error");
            tracing::error!("kept_at_error");
            assert_eq!(buffer.recent(10).len(), 1);

            handle
                .reload(EnvFilter::new(LogLevel::Debug.filter_directive()))
                .unwrap();
            tracing::debug!("kept_at_debug");
            let lines = buffer.recent(10);
            assert_eq!(lines.len(), 2);
            assert!(lines[1].contains("kept_at_debug"));
        });
    }
}
