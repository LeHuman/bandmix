# Changelog

All notable changes to this project will be documented in this file.

## [1.0.1] - 2026-12-11

### 🐛 Bug Fixes

- :bug: Follow redirects when downloading visualizer assets, restoring Stems model downloads from Hugging Face.

## [1.0.0] - 2026-12-11

### ✨ Features

- :sparkles: Browse the playback queue, settings, and diagnostics in a terminal UI.
- :sparkles: Choose audio-reactive frequency bands, enhanced pitch and beat cues, or optional stem analysis.
- :sparkles: Add staged audio output and genre filter controls with saved Blacklist and Whitelist modes.
- :sparkles: Apply confirmed genre filters to newly admitted albums without changing current or queued songs.
- :sparkles: Log playback transition timing, delayed preparations, and stalls in the player loop or playback position.
- :sparkles: Prepare the next song early for automatic transitions within the same album.
- :sparkles: Show genre and tag hints in the now-playing header when available.

### 🐛 Bug Fixes

- :bug: Preserve loaded track identity through navigation, end-of-track handling, and restart restoration.
- :bug: Keep queued tracks playable after discovery exhausts.
- :bug: Save playback position and listening history atomically, with backup recovery after interrupted writes.
- :bug: Match Bandcamp genre aliases and apply filter changes while audio startup waits.
- :bug: Embed the Windows icon resource when cross-compiling, so media controls start.
- :bug: Start on the first discovered unheard track after a restart, resuming its saved position when applicable, without clearing the selection on a date change.

### 🔧 Build and release

- Use the published `atomic-config` crate for settings; builds no longer require a sibling checkout.
- Build and verify Linux and Windows release archives and SHA-256 checksums before publishing a tagged release.

### 📚 Documentation

- :memo: Update navigation, filtering, and restore behavior documentation.

## [0.1.6] - 2025-08-24

### 🚀 Features

- :sparkles: Restart audio on error
- :zap: Cache stream requests
- :zap: reqwest caching
- :children_crossing: retry reqwests
- :sparkles: Cached song position
- :sparkles: Unmark songs triggered by previous

### 🐛 Bug Fixes

- :bug: Audio restart failing on url

### 🚜 Refactor

- :recycle: Breakout client to its own module

### 📚 Documentation

- :memo: Update CHANGELOG.md

### 🎨 Styling

- :art: Clippy fix
- :art: cargo fmt
- :art: Clippy

### ⚙️ Miscellaneous Tasks

- :memo: Add Metadata colors
- :memo: Update README.md
- :technologist: Add vscode configs
- :construction_worker: Only run pipeline on latest commit for ref
- :green_heart: Revert for now
- :green_heart: Don't check semver
- :green_heart: Project specific steps
- :construction_worker: Only run CI on src changes
- :construction_worker: Additional paths
- :bookmark: Release v0.1.6

### Build

- *(deps)* Bump tokio from 1.44.0 to 1.44.1
- *(deps)* Bump reqwest from 0.12.12 to 0.12.14
- *(deps)* Bump reqwest from 0.12.14 to 0.12.15
- *(deps)* Bump souvlaki from 0.8.1 to 0.8.2
- *(deps)* Bump tokio from 1.44.1 to 1.44.2
- *(deps)* Bump anyhow from 1.0.97 to 1.0.98
- *(deps)* Bump savefile from 0.18.5 to 0.18.6
- *(deps)* Bump chrono from 0.4.40 to 0.4.41
- *(deps)* Bump reqwest from 0.12.15 to 0.12.19
- *(deps)* Bump embed-resource from 3.0.2 to 3.0.3
- *(deps)* Bump embed-resource from 3.0.3 to 3.0.4
- *(deps)* Bump reqwest from 0.12.19 to 0.12.20
- *(deps)* Bump reqwest from 0.12.20 to 0.12.21
- *(deps)* Bump souvlaki from 0.8.2 to 0.8.3
- *(deps)* Bump reqwest from 0.12.21 to 0.12.22
- *(deps)* Bump embed-resource from 3.0.4 to 3.0.5
- *(deps)* Bump savefile from 0.18.6 to 0.18.7
- *(deps)* Bump strum from 0.27.1 to 0.27.2
- *(deps)* Bump localsavefile from 0.2.12 to 0.2.13
- *(deps)* Bump anyhow from 1.0.98 to 1.0.99
- *(deps)* Bump reqwest from 0.12.22 to 0.12.23
- :arrow_up: Update dependencies
- :heavy_minus_sign: Remove uneeded dependency
- :wrench: machete ignore savefile
- *(deps)* Bump actions/checkout from 4 to 5
- *(deps)* Bump obi1kenobi/cargo-semver-checks-action from 2.6 to 2.8

## [0.1.5] - 2025-03-09

### ⚙️ Miscellaneous Tasks

- :green_heart: Allow unsafe code
- :construction_worker: Add auto merge and release
- :bookmark: Release v0.1.5

### Build

- :arrow_up: Update dependencies

## [0.1.4] - 2024-12-08

### 🐛 Bug Fixes

- :green_heart: Add cargo lock

### 📚 Documentation

- :memo: Update README.md
- :memo: Update CHANGELOG.md

### ⚙️ Miscellaneous Tasks

- :green_heart: Only compile for Windows and Ubuntu
- :green_heart: Install packages on publishing to Cargo
- :rotating_light: Ignore result
- :bookmark: Release v0.1.4

### Build

- *(deps)* Bump rustsec/audit-check from 1.4.1 to 2.0.0
- *(deps)* Update stream-download requirement from 0.7.0 to 0.9.0
- :arrow_up: Cargo upgrade dependencies
- :arrow_up: Update dependencies

## [0.1.3] - 2024-08-06

### 🐛 Bug Fixes

- :art: Use thread builder
- :bug: Add to ALBUM_LISTENS
- :loud_sound: output filtered albums

### 🚜 Refactor

- :zap: Store albums and tracks once
- :art: Clean up Clippy

### 📚 Documentation

- :memo: Update CHANGELOG.md

### ⚡ Performance

- :zap: memo tralbum album data

### 🎨 Styling

- :art: Clear up clippy

### ⚙️ Miscellaneous Tasks

- :bookmark: Bump version

### Build

- :heavy_plus_sign: add html-escape for titles

## [0.1.2] - 2024-08-03

### 🐛 Bug Fixes

- :ambulance: Fix track loading from freezing after time

### 📚 Documentation

- :memo: Add description and badges
- :memo: Remove docs
- :memo: Update Status
- :memo: Update README.md metadata
- :memo: Update CHANGELOG.md

### ⚙️ Miscellaneous Tasks

- :green_heart: Allow manual CD
- :green_heart: Install missing packages
- :wrench: Add repo and license

### Build

- *(deps)* Update stream-download requirement from 0.6.0 to 0.7.0
- :bookmark: Bump version

## [0.1.1] - 2024-07-28

### 🚀 Features

- :tada: Initial commit
- :sparkles: Add icon on Windows

### 🐛 Bug Fixes

- :bug: Default behavior on non-windows

### 🚜 Refactor

- :heavy_plus_sign: use localsavefile
- :art: Clean up clippy errors

### 📚 Documentation

- :memo: Add CHANGELOG.md
- :memo: Update README.md
- :memo: Clarify on running
- :memo: Add install command

### 🧪 Testing

- :heavy_minus_sign: Remove serde_json dependency

### ⚙️ Miscellaneous Tasks

- :wastebasket: Remove .cache folder
- :green_heart: Add template CI/CD
- :pushpin: Update platform specifc dependencies
- :green_heart: Install libasound2-dev on Linux
- :green_heart: add libdbus-1-dev on Linux
- :green_heart: Attempt to use zbus
- :rocket: Deploy to cargo
- :bookmark: Bump version

### Build

- :green_heart: Use target_os

<!-- generated by git-cliff -->
