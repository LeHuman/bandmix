# TUI freeze fix notes

Historical troubleshooting note; see `src/tui.rs` and `src/tui/terminal.rs` for the current implementation.

The TUI takes a `TuiFrame` snapshot while holding `app_state`, then releases the
mutex before album-art work, title updates, `terminal.draw`, and input polling.
This prevents a slow Windows console or ConPTY write from blocking the player
thread's state updates. Navigation rendering also materializes only a bounded
window around the cursor instead of rebuilding the complete heard history on
every frame.

On Windows, `TerminalGuard` disables QuickEdit while the TUI owns console input
when a real console input handle is available. It records and restores the
exact original console mode. If `GetConsoleMode` fails, as can happen for a
pseudoconsole such as Windows Terminal, QuickEdit is left unchanged and the
TUI continues through crossterm's normal input path. Terminal cleanup restores
raw mode and the alternate screen on both normal exit and panic unwinding.

The window title is cached and only sent when its text changes. Input polling
uses a 50 ms upper bound so redraws remain responsive without busy-spinning.
The title scroll and progress updates therefore do not require repeated title
writes or a long input wait.

The audio `FinishedSource` wrapper remains enabled so natural track completion
continues to notify the player. Download progress callbacks are intentionally
not logged per chunk; start, decode, completion, and failure diagnostics remain.
