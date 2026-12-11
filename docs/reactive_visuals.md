# Reactive visuals

Open `s` > Visuals > reactive visuals. Select a mode with `Enter`, then press
`a` to apply it. `Esc` closes the picker without applying or downloading anything.

| Mode | Behavior |
| --- | --- |
| `off` | Default, including for existing settings. No animation or model or runtime download. |
| `bands` | Native low/mid/high energy and transient envelopes. No inference or downloads. |
| `enhanced` | Adds onset/beat tracking, tonal color changes, and experimental Basic Pitch estimates. Uses bands alone while preparing or if loading/inference fails. |
| `stems` | Uses four independent estimates for drums, bass, vocals, and other instruments. Processes the buffered track in the background on CPU. Uses mix analysis until there are stem cues at the current position. |

The effect lives in structure the player already draws (the header divider,
the seek bar, and the sidebar gutter beside a cover) plus a subtle glow on
the blurred album background when Immersive art is active. Outer terminal
padding stays clean. Text colors, the playback time label, queue highlights,
and the sharp cover art stay fixed. Text over the blurred surround keeps a
low brightness ceiling so it stays readable. The effect settles when paused,
quiet, or too small to render.

Enhanced uses Basic Pitch on the mix, not isolated instruments. Its pitch
estimate is a color cue, not a transcription. It takes roughly two seconds of
contiguous audio to prime the model. No audio or track titles are sent to the
download hosts.

Stems keeps the original stereo mix on the output device. On the header rule,
bass fills the center, other instruments sit around it, vocals form the outer
wings, and drums mark symmetric quarter points and the seek playhead. On the
blurred background, bass blooms warm from below, vocals lift color across the
middle, other instruments tint the top with light sparkles, and drums pulse an
outward ring. There is no pitch model running at the same time. The decoder
reads the existing playback buffer with its own cursor. It does not schedule a
second download or make playback wait for separation.

Vocals have the least smoothing so syllables register clearly. Percussion
also responds quickly, while bass and other instruments use slower attack and
decay in the main view. Muted percussion ticks mark fast drum attacks on the
divider, sidebar join, playhead, and left/right blurred edge, even during dense
breakbeats between bright accents. Bright percussion accents start at least
400 ms apart, and a sustained peak must drop before it can trigger again. The
limit carries across track changes. The mix beat gives active bass visuals a
small lift when the bass stem is already active; it does not trigger bright
percussion accents in Stems mode.

The Visuals settings panel shows unsmoothed, band-limited stem RMS in dBFS
and a separate mix beat pulse. These meters bypass the visual smoothing and
flash limit. They show what the analyzer detects, not the strength of the
rendered effect.

**Visual timing** adjusts the effect and meters in 10 ms steps. Lag is useful
if the visuals arrive before you hear the beat over Bluetooth. Lead works for
precomputed stems only; the mix beat cannot predict future detector values.
The setting does not delay the audio or change the playback position.

**Refresh rate** can be capped at 5 to 240 FPS or set to **Uncapped**. The
default remains 20 FPS. Uncapped draws as fast as the terminal permits and
can use more CPU. Monitor refresh is not detected. Between playback updates,
the main view blends continuous cues for up to 50 ms. This does not add model
work or extend bright flashes. The diagnostic readings stay raw.

## Optional assets

- Enhanced fetches Spotify's Basic Pitch v0.4.0 ONNX weights (230,444 bytes).
- If no configured ONNX Runtime can be used, Windows x64 or Linux x64 (glibc
  2.28+) downloads the CPU runtime from Microsoft's pinned ONNX Runtime 1.31.0
  wheel on PyPI. Only the native library and license notices are extracted;
  Python, CUDA, and system-level installation are not required. The Windows
  library needs the Microsoft Visual C++ 2015-2022 x64 runtime.
- Both the model and runtime downloads are size- and SHA-256-checked. Bandmix
  manages them in its `reactive-v1` cache directory. Switching away from Enhanced
  releases the session and removes the model. The separate native runtime and
  notices stay cached because Windows can keep the loaded DLL mapped until exit.
- For GPU evaluation, point `BANDMIX_ONNX_RUNTIME` at an **absolute path** to an
  installed, trusted ONNX Runtime 1.31+ native library. Install its GPU provider
  dependencies yourself. The managed download is CPU-only. Bandmix tries CUDA
  on Windows and Linux and DirectML on Windows when the installed runtime
  exposes them. Restart Bandmix after replacing a runtime; ONNX Runtime is loaded
  once per process. Check the active provider in Visuals settings.
- Stems fetches about 157 MB of hash-pinned Spleeter model weights after you
  apply the setting. The same shared native runtime may also need to download
  once. Switching away from Stems unloads all four sessions and removes their
  weights and notices. The shared native runtime remains cached.

## Playback and evaluation

The tap passes the original PCM through unchanged. Bounded, nonblocking queues
feed the analysis and inference workers. The player accepts only sufficiently
recent cues for its current source and position; late data does not hold up
playback. The CPU session uses one thread without idle spinning.

Test Off, Bands, and Enhanced with the same beat-heavy, live, and ambient
tracks. Check silence, pause/resume, seek, both kinds of track transition,
output-device changes, and narrow terminals. Measure incremental CPU time and
peak working set under representative power profiles. Judge visual alignment
against audible output, including Bluetooth, not only the player clock.

For a reproducible Windows diagnostic, cross-build the release test harness:

```sh
cargo test --locked --release --target x86_64-pc-windows-gnu --no-run
```

Run that test executable in an interactive Windows session.
Repeat with `BANDMIX_TEST_REACTIVE_MODE` set to `off`, `bands`, and `enhanced`:

```powershell
$env:BANDMIX_TEST_REACTIVE_MODE = 'bands'
.\bandmix-tests.exe reactive::tests::windows_playback_budget_fixture --ignored --exact --nocapture
```

It uses a quiet 17-second synthetic fixture on the current default device, not
live player caches or Bandcamp. Measure CPU seconds and peak working set for
each fresh process during the timed section. Subtract Off's CPU seconds and
divide by elapsed seconds to get the fraction of one logical core. A normal
decoder position is not proof of a clean acoustic output. This fixture cannot
replace listening to the installed app while watching its divider.
