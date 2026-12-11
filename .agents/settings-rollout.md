# Settings rollout record

Historical implementation and validation checklist. Status reflects the rollout record, not the current backlog or proof of behavior on every platform. See [Settings system](../docs/settings_system.md) for the current design.

## Model and debounced persistence

- [x] Implement `AppSettings` and `VersionedConfig` in `src/settings.rs`.
- [x] Implement the debounced write-through manager: dirty flag, timer, then atomic write.
- [x] Integrate `Settings` into the TUI application state.
- [x] Initialize a missing settings file at the platform config path; keep error fallback memory-only rather than writing a relative file.
- [x] Test update, debounce, flush, reload, failed-write retry, and memory-only fallback with isolated temporary paths.

## Non-blocking audio manager

- [x] Implement the `AudioManager` actor and a single in-flight blocking open worker.
- [x] Implement commit-time generation fencing.
- [x] Integrate candidate acceptance and retained stream leases into playback migration.
- [x] Implement the bounded OS topology monitor and automatic selected-device restoration.
- [x] Expose `AudioOutputStatus` in the audio settings panel.
- [x] Apply persisted master volume at startup and live volume changes to active and replacement sinks.

## TUI control panel

- [x] Implement `SettingsView` layout and navigation.
- [x] Wire up the `s` shortcut and `SettingsEffect` event queue.
- [x] Apply artwork, palette, and auto log/stat settings live.
- [x] Apply refresh-rate changes live.

## Validation

- [x] Deterministic software race tests for generation fencing, stale candidates, worker ordering, recovery, and replacement ordering.
- [x] Test settings debounce, round-trip persistence, failed-write retry, and `atomic-config` locking/replacement behavior with isolated files.
- [ ] Validate rapid device switching for audible gaps, overlap, and ghost audio.
- [ ] Validate selected-device loss, default fallback, and selected-device restoration through physical unplug/replug.
- [ ] Validate Windows audio opening, switching, and recovery in the installed application.
