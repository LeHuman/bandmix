<!-- TITLE: bandmix -->
<!-- FONT: Mytupi -->
<!-- COLOR: #1a1715, #aa7363, #e2e2e2 -->
<!-- KEYWORDS: music, streaming  -->
<!-- LANGUAGES: Rust -->
<!-- TECHNOLOGY: RESTful API, HTTP -->

<!-- LOGO -->
![Logo](<images/bandmix.png>)

[![Crates.io](https://img.shields.io/crates/v/bandmix.svg)](https://crates.io/crates/bandmix)
[![CI](https://github.com/lehuman/bandmix/workflows/CI/badge.svg)](https://github.com/lehuman/bandmix/actions)

[About](#about) - [Usage](#usage) - [Related](#related) - [License](#license) - [Contribution](#contribution)

## Status

<!-- STATUS -->
**Active**

## About
<!-- DESCRIPTION START -->
Bandmix is a terminal player for [Bandcamp Discover](https://bandcamp.com/discover). It queues tracks in album order, remembers listening history, and can display visuals that react to the audio.
<!-- DESCRIPTION END -->

### Why
<!-- WHY START -->
Listen through albums from Discover without manually selecting the next track.
<!-- WHY END -->

## Usage

### Install

Download a Linux or Windows archive from [GitHub Releases](https://github.com/LeHuman/bandmix/releases) and run the extracted binary in a terminal. On Linux, the binary requires ALSA (`libasound2` on Debian/Ubuntu or `alsa-lib` on Fedora).

To install from source with a current stable [Rust](https://www.rust-lang.org/) toolchain:

```sh
cargo install bandmix --locked
```

Source builds also need CMake and libclang, plus NASM and the MSVC C++ toolchain on Windows, or the ALSA and D-Bus development packages on Linux. Use a CMake version that supports the installed Visual Studio toolchain.

### Running

```sh
bandmix
```

Press `p` to play or pause, `n`/`b` for next or previous, `←`/`→` to seek, `s` for settings, and `q` to quit. For command-line options, run `bandmix --help`.

Settings include genre filtering, audio output, and reactive visuals. Frequency-band visuals require no model download; Enhanced and Stems download optional assets when enabled. Bandmix stores settings and listening history in the platform's application directories.

## Related

- pombadev/[sunny](https://github.com/pombadev/sunny)
- JasonWei512/[code-radio-cli](https://github.com/JasonWei512/code-radio-cli)
- phunks/[bcradio](https://github.com/phunks/bcradio)
- michaelherger/[Bandcamp-API](https://github.com/michaelherger/Bandcamp-API)

## License

Licensed under either of

- Apache License, Version 2.0
   ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license
   ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

## Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.

See [CONTRIBUTING.md](CONTRIBUTING.md).
