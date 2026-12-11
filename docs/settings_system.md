# Settings system

## 1. Persistence Layer (`atomic-config` crate)
The system uses `atomic-config` for human-readable, versioned configuration.

- **Format**: Versioned TOML.
- **Atomic Writes**: Uses the `Write Temp -> Sync -> Atomic Rename` pattern.
- **Versioning**: Implements a `VersionedConfig` trait with an explicit migration chain (e.g., V1 -> V2).
- **Default Merging**: Uses `#[serde(default)]` to ensure new fields in updates don't break existing config files.
- **Debounced Write-Through**:
    - Settings mutations update in-memory state and mark the config as "dirty".
    - A background timer coalesces rapid changes (e.g., volume sliders) into a single write after a quiet period.
    - Final synchronous flush on clean shutdown.

## 2. Audio Management (`AudioManager`)
The `AudioManager` is a decoupled actor that coordinates audio-stream creation and output selection.

### Architecture
- **Stream Lifetime**: The manager backend creates streams. Playback may retain a shared opaque `StreamLease` with its mixer while using an accepted stream. Releasing the manager's reference does not stop playback while another lease reference remains; the stream is finally destroyed when the last lease is released, which can be from playback.
- **Non-blocking requests**: UI selections and topology notices update the authoritative desired selection and request generation synchronously under the state gate, then publish the matching watch request and snapshot before releasing that gate. Watch values only wake the actor; after each event or open completion it reads the latest authoritative request. Device opening runs on one `spawn_blocking` worker at a time; the actor coalesces arrivals while the backend open is blocked. Dropping the last manager sender waits for the current uninterruptible backend open before the worker exits.
- **Generation Fencing (Commit-Time Validation)**:
    - Request generation and accepted active generation are distinct. Request generation advances on arrival, while active generation advances only when playback accepts a candidate.
    - Opening creates a candidate only. A candidate includes generation, requested/resolved names, fallback status, mixer, and an opaque `StreamLease`.
    - `snapshot()` returns a coherent active/candidate view with a monotonically increasing publication revision. `subscribe()` is a watch channel for changes. Request and snapshot publication is serialized with state changes, and replaced snapshots/leases are dropped after releasing the state gate. `selection_gate()` exposes the shared synchronous commit lock; `accept_candidate(generation)` accepts only the current generation. The caller takes retired candidates from the guard and drops them after releasing the gate.
    - `get_handle()` and `get_generation()` remain compatibility wrappers for existing callers. They do not provide the lease lifetime guarantees required by playback migration.
- **Audio Sync Logic**:
    - **Default Mode** (`output_device == None`): Resolve the host's default output explicitly and open that device.
    - **Selected Mode** (`output_device == Some(name)`): Require one exact, unique enumerated name. Missing, ambiguous, enumeration failure, or selected open failure uses the host default. If fallback also fails, retain the prior active output and publish candidate failure.
    - Selected names remain persisted unchanged. A fallback candidate is marked `DegradedFallback`; `Stable`/`DegradedFallback` status is applied to active status only after playback accepts the candidate.
    - Each actual stream configuration attempt has a unique health token, separate from request generation. Its callback invalidates that token synchronously before notifying the actor. Acceptance and callback invalidation serialize on the token lock; whichever acquires it first is the linearization point. Failed selected-device attempts and Rodio config retries use separate tokens, so a late error from an abandoned attempt cannot poison the successful fallback stream. The actor removes matching failed candidates and active outputs, preventing a failed candidate from being accepted again. An accepted active stream failure causes one immediate fenced reopen using the preserved desired selection; a failed recovery candidate does not automatically loop. Playback seeds the persisted output selection before first open, waits asynchronously for readiness, and migrates accepted candidates transactionally while retaining the stream lease. A bounded topology monitor polls every two seconds on a blocking worker, separate from playback/rendering. It compares the default output name/configuration and exact selected-name match count plus configuration when unique. The first successful result seeds a baseline; enumeration failures warn and retain the last successful signature. A changed default triggers a reopen in default mode; for a healthy selected output, only disappearance, ambiguity, or configuration change of that selected name triggers a reopen. While using the default fallback for a saved selection, selected-device and default changes are relevant, including when the selected device is still enumerated but cannot be opened. Unchanged topology does not repeatedly retry failed opens. Brief output gaps during migration are expected.
    - Device names are not stable identities. Signatures use device name, sample rate, channel count, and sample format. A physical replacement with the same name and configuration cannot be distinguished from the original device. Detection delay includes the two-second poll cadence plus enumeration, scheduling, and any failed poll; the first successful poll only seeds the baseline. The signature does not establish hardware identity.

### Runtime Status
The manager exposes a state machine for TUI observability:
- `Stable`: An accepted healthy output is configured for the desired device. Playback can be paused.
- `Reconfiguring`: No accepted output exists yet. While a candidate is pending and an old output remains accepted, status continues to describe that active output; inspect `candidate_status` for the pending/open result.
- `DegradedFallback`: Locked device missing; using system default.
- `Unavailable`: No usable audio device found.
- `Failed { error }`: Stream creation failed.

## 3. TUI Integration (`SettingsView`)
The settings page is a separate state in the TUI machine.

### Layout & Interaction
- **View**: Master-Detail layout (Category List $\rightarrow$ Options).
- **Shortcut**: Press `s` to open or close Settings. The player help bar also shows this shortcut.
- **Interaction**: `Enter` to cycle enums, `Space` to toggle booleans, and "Reset to Default" buttons.

### The "Typed Effects" Bridge
The UI does not mutate the engine directly. It emits `SettingsEffect` events to a central reducer:
- `InvalidateLayout` $\rightarrow$ Triggers a re-calculation of artwork breakpoints.
- `UpdateRefreshRate(fps)` $\rightarrow$ Updates TUI event loop timer.
- `ReconfigureAudio(selection)` $\rightarrow$ Queued to the `AudioManager`.
    - **Live Apply**: Refresh rate changes apply on the next render boundary. Master volume is delivered through a watch mailbox and applies immediately to the active sink and to replacement sinks. Output-device selection is queued to AudioManager.

## 4. Validation limits

Automated tests establish software ordering and filesystem failure behavior. They do not establish power-loss durability, audible continuity, or physical device topology behavior. CPAL device signatures use names and configurations rather than stable hardware IDs, so replacements with identical signatures may not be detected.
