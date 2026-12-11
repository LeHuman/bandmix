use crossterm::{
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::io;

pub(super) struct TerminalGuard {
    #[cfg(target_os = "windows")]
    _quick_edit: WindowsQuickEditGuard,
}

impl TerminalGuard {
    pub(super) fn enter() -> anyhow::Result<Self> {
        #[cfg(target_os = "windows")]
        let quick_edit = WindowsQuickEditGuard::enter();

        enable_raw_mode()?;
        if let Err(error) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(error.into());
        }
        Ok(Self {
            #[cfg(target_os = "windows")]
            _quick_edit: quick_edit,
        })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

/// Disables Windows Console QuickEdit while the TUI owns console input.
///
/// `GetConsoleMode` is also the capability check: pseudoconsole-backed
/// terminals such as Windows Terminal may not expose a console input handle.
/// In that case this guard is inert and the TUI continues using crossterm's
/// terminal input path.
#[cfg(target_os = "windows")]
struct WindowsQuickEditGuard {
    handle: Option<windows::Win32::Foundation::HANDLE>,
    original_mode: windows::Win32::System::Console::CONSOLE_MODE,
}

#[cfg(target_os = "windows")]
impl WindowsQuickEditGuard {
    fn enter() -> Self {
        use windows::Win32::System::Console::{
            GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_EXTENDED_FLAGS,
            ENABLE_QUICK_EDIT_MODE, STD_INPUT_HANDLE,
        };

        let Ok(handle) = (unsafe { GetStdHandle(STD_INPUT_HANDLE) }) else {
            tracing::debug!(
                "Windows console input handle unavailable; leaving QuickEdit unchanged"
            );
            return Self::disabled();
        };

        let mut original_mode = windows::Win32::System::Console::CONSOLE_MODE(0);
        if unsafe { GetConsoleMode(handle, &mut original_mode) }.is_err() {
            tracing::debug!("Windows console input mode unavailable; leaving QuickEdit unchanged");
            return Self::disabled();
        }

        if original_mode.0 & ENABLE_QUICK_EDIT_MODE.0 == 0 {
            return Self::disabled();
        }

        // Windows requires ENABLE_EXTENDED_FLAGS when changing QuickEdit.
        // Restore the exact mode saved above in Drop, including any flags that
        // were not relevant to this change.
        let new_mode = windows::Win32::System::Console::CONSOLE_MODE(
            (original_mode.0 | ENABLE_EXTENDED_FLAGS.0) & !ENABLE_QUICK_EDIT_MODE.0,
        );
        if unsafe { SetConsoleMode(handle, new_mode) }.is_err() {
            tracing::debug!("unable to disable Windows console QuickEdit; leaving it unchanged");
            return Self::disabled();
        }

        Self {
            handle: Some(handle),
            original_mode,
        }
    }

    fn disabled() -> Self {
        Self {
            handle: None,
            original_mode: windows::Win32::System::Console::CONSOLE_MODE(0),
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsQuickEditGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle {
            use windows::Win32::System::Console::SetConsoleMode;

            let _ = unsafe { SetConsoleMode(handle, self.original_mode) };
        }
    }
}

pub(super) fn capture_frame_to_file(buffer: &ratatui::buffer::Buffer) -> anyhow::Result<()> {
    let area = buffer.area();
    let mut output = String::new();

    for y in 0..area.height {
        let mut line = String::new();
        for x in 0..area.width {
            let cell = &buffer[(x, y)];
            line.push_str(cell.symbol());
        }
        output.push_str(&line);
        output.push('\n');
    }

    let frame_dir = crate::temp::get_temp_dir(crate::temp::paths::FRAMES);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = frame_dir.join(format!("frame_{timestamp}.txt"));
    std::fs::write(&path, output)?;

    Ok(())
}
