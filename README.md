# Nimbus

A native, low-latency **Xbox Remote Play** (stream from your own console) and
**Xbox Cloud Gaming** (xCloud / Game Pass) client for **Apple Silicon Macs**,
**Steam Deck / x86_64 Linux**, and **Windows x86_64**, written in Rust.

Inspired by [Greenlight](https://github.com/unknownskl/greenlight), but instead
of wrapping the web player in Electron, every stage of the pipeline is native
and tuned for picture quality, frame rate and latency:

```
UDP ─► str0m (WebRTC, sans-IO) ─► H.264 frames ─► VideoToolbox (Mac) / VA-API (Deck) / Media Foundation or OpenH264 (Windows) ─► wgpu (YUV→RGB + optional FSR1 / CAS) ─► display
                     ▲                                                                                        
controller events (gilrs, own thread) ─► input packets (sent immediately, no polling loop)
```

## Install

**macOS Apple Silicon**

```sh
curl -fsSL https://cdn.jsdelivr.net/gh/chneau/nimbus@main/scripts/install-macos.sh | bash
```

**Steam Deck / x86_64 Linux**

```sh
curl -fsSL https://cdn.jsdelivr.net/gh/chneau/nimbus@main/scripts/install-deck.sh | bash
```

Close Steam before installing on a Steam Deck.

**Windows x86_64**

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://cdn.jsdelivr.net/gh/chneau/nimbus@main/scripts/install-windows.ps1 | iex"
```

The macOS installer uses `/Applications` when writable, otherwise
`~/Applications`. Windows installs under `%LOCALAPPDATA%\Nimbus` and creates a
Start Menu shortcut.

## Why it's better than a browser-based client

| | Greenlight (Electron / Chromium WebRTC) | Nimbus |
|---|---|---|
| Resolution / bitrate | 720p or 1080p (`windows` device profile) | **1080p high-bitrate profile by default** (`tizen` device profile, the trick Better xCloud uses) |
| H.264 profile | Main preferred via `setCodecPreferences` | Main preferred too, plus an optional High-profile offer |
| Jitter buffer | Chromium's adaptive playout delay buffer | **adaptive 40–150 ms reorder/playout buffer** (default 50 ms) paced from RTP timestamps; `NIMBUS_PLAYOUT_MS` tunes or disables it |
| Decode | Chromium pipeline (VA-API often disabled on Linux, i.e. software decode on the Deck) | Mac: **VideoToolbox called directly**, decoded frames rendered straight from GPU memory (zero copy). Deck: FFmpeg's H.264 decoder with **VA-API**; DMA-BUF import into Vulkan when the driver exposes it, otherwise CPU transfer. Windows: Media Foundation **hardware decode** with bundled OpenH264 CPU fallback. One frame in → one frame out after playout ordering |
| Presentation | `<video>` / canvas through the browser compositor | dedicated render thread, paced playout deadlines, "latest frame wins" mailbox, selectable mailbox / FIFO(1) / immediate presentation |
| Controller input | `navigator.getGamepads()` polled every 16 ms | **event driven**: a dedicated thread blocks on the controller (IOKit HID on Mac, evdev on the Deck) and every change/release is flushed immediately (+16 ms heartbeat); F1 reports app-event→packet latency plus coalesced/dropped counters |
| Packet loss | frozen until a keyframe arrives | same freeze-until-keyframe behaviour (PLI + control message), but resumes after 700 ms if the encoder uses intra refresh instead |
| Image | bilinear scaling | optional FSR1-style EASU + RCAS upscaling when the stream is smaller than the display; CAS-style luma sharpening otherwise |
| Remote play connectivity | host candidates + Teredo | host + Teredo + console direct IPs + **STUN server-reflexive** candidates |
| macOS | — | Game Mode enabled in the app bundle (higher priority, doubled Bluetooth controller polling) |

Measured against the local mock stream (1080p60 at 14 Mb/s, release build):
about 2 ms decode, a 50 ms playout buffer by default, and a steady 60 fps
with no dropped frames after startup; end-to-end latency is about 50–65 ms
depending on vsync phase. The stats overlay (F1) shows the live breakdown
(playout buffer + network/queue + decode + render).

## Features

* Microsoft sign-in with a **device code + QR code** (scan it from your phone,
  ideal on a Steam Deck), automatic token refresh.
* **My consoles**: lists consoles with remote features enabled, wakes them from
  sleep, streams with Teredo / direct-IP candidates for out-of-home play.
* **Cloud gaming**: Game Pass Ultimate (or the free-to-play offering) library
  with artwork, search, "jump back in" row, queue / wait-time display.
* **Doctor**: checks SteamOS channel/version and Wi-Fi roaming state. On
  SteamOS it can switch to Preview and install the staged update, and
  on Linux it can pin the active Wi-Fi BSSID or undo it to stop background
  roaming scans. System fixes use `pkexec` and may ask for authorization.
* Fully **controller-driven UI**: D-pad / stick to move, A select, B back, LB/RB
  to switch tabs, Y to refresh. The right stick scrolls lists with a speed ramp;
  focus navigation scrolls the focused item back into view. Big targets, no
  combo boxes.
* In-stream menu (**View + Menu**, or Esc): resume, **Xbox button** (the
  Steam Deck has no usable guide button), stats, fullscreen, request keyframe,
  disconnect.
* Keyboard fallback when no controller is connected (Greenlight layout:
  Enter=A, Backspace=B, X, Y, arrows=D-pad, WASD=left stick, `[`/`]`=bumpers,
  `-`/`=`=triggers, M=Menu, V=View, N=Nexus).
* **Forced presentation FPS** (Off/24/30/40/60): caps presentation independently
  of decode; useful for a 30 fps target on a 60 fps stream.
* Hotkeys: **F1** stats, **F11** fullscreen, **Esc/F10** menu.

## Getting started

Everything is managed by [mise](https://mise.jdx.dev): the Rust toolchain and
the FFmpeg CLI used for mock media. No Homebrew, and no C libraries to build on macOS: the
window (winit), controllers (gilrs), audio output (cpal) and Opus decoding are
Rust, and video is decoded by VideoToolbox. On a fresh clone:

```sh
mise trust
mise install
mise run app
```

The only prerequisite on the Mac is the Xcode Command Line Tools
(`xcode-select --install`). The app only links system frameworks, so it is
self-contained.

`mise tasks` lists everything:

| Task | What it does |
|---|---|
| `mise run app` / `dev` | run Nimbus (release / debug) |
| `mise run build` | release build (`target/release/nimbus`) |
| `mise run lint` / `fmt` | clippy + rustfmt check, format |
| `mise run mock` | run Nimbus against the local mock server (no account needed) |
| `mise run mock:server` / `mock:media` | just the mock server / regenerate its mock media |
| `mise run bundle:macos` | self-contained `target/Nimbus.app` |
| `mise run dmg:macos` | `target/Nimbus-<version>-macos-arm64.dmg` (drag-to-Applications installer) |
| `mise run release:macos` | build the DMG and publish GitHub release `v<version>` with generated notes (`--draft` / `--prerelease` pass through) |
| `mise run deck:build` | Steam Deck (x86_64 Linux) release in Docker → `target/deck/` |
| `mise run release:deck` | build and publish the Steam Deck tarball as a GitHub release (optional tag; defaults to the next `v<version>-deck[.N]`) |
| `mise run ffmpeg` / `setup` | Linux build only: static FFmpeg (H.264 + VA-API); a no-op elsewhere |
| `mise run windows:build` | native Windows release ZIP under `target/windows/` |
| `mise run windows:release` | publish the Windows ZIP and checksum to GitHub |

Plain `cargo …` commands work too inside a mise-activated shell.

### Windows

Windows prefers the Media Foundation hardware H.264 decoder, with the bundled OpenH264 decoder as fallback. It needs the Rust MSVC toolchain
plus `nasm` for the decoder build. Install `nasm` (for example
`choco install nasm`) and make it available on `PATH`. In PowerShell:

```powershell
cargo build --release -p nimbus
packaging/windows/build.ps1
```

`packaging/windows/build.ps1` writes `target/windows/nimbus-windows-x86_64.zip`
and `SHA256SUMS`. If no Media Foundation hardware decoder is available, OpenH264
CPU decode is used; Settings → Advanced can force it. VA-API/DMA-BUF and the
SteamOS-specific Doctor actions do not apply.

### Steam Deck

This fork also ships **prebuilt Deck binaries**: grab
`nimbus-linux-x86_64.tar.gz` from
[Releases](https://github.com/chneau/nimbus/releases), or build the same
artifact with `mise run deck:build`.

### Steam Deck installer details

The Deck installer installs `~/Applications/nimbus`, the icon and desktop
entry, verifies the release checksum, and adds a Nimbus non-Steam shortcut to
the active Steam user. If Steam is open, close it and rerun; or use
`--stop-steam` to shut Steam down first. Other flags: `--version TAG`,
`--no-shortcut`, `--prefix DIR`.

`mise run deck:build` (needs Docker, e.g. OrbStack / Docker Desktop) builds in
an Ubuntu 22.04 container (glibc 2.35), using the same mise toolchain plus a
minimal static FFmpeg (H.264 decoder + VA-API, built from source), and
writes `target/deck/nimbus` plus a tarball (and an AppImage when
`appimagetool` is available). `mise run release:deck [tag]` builds the same
artifact, writes `SHA256SUMS`, and publishes it with generated release notes.
On SteamOS/gamescope the UI scale is pinned to 1 so the 1280×800 layout is
correct without environment variables. The binary only depends on glibc,
libva, libdrm, libudev and libasound (all present on SteamOS; ALSA is routed to
PipeWire); the X11 libraries are loaded at runtime. Then:

1. Desktop Mode → copy `target/deck/nimbus` to e.g. `~/Applications`.
2. Steam → *Add a Non-Steam Game* → pick it.
3. In Gaming Mode use the **Gamepad** controller layout. View + Menu opens
   Nimbus' menu; the Steam and "…" buttons stay with Steam. Steam Input
   presents the Deck's controls (and any PS4/PS5/Switch pad you connect) as a
   virtual Xbox pad; Nimbus skips the physical devices Steam lists in
   `SDL_GAMECONTROLLER_IGNORE_DEVICES`, so nothing shows up twice. Text
   fields open Steam's on-screen keyboard.
4. Sign in by scanning the QR code with your phone.

## Running without a console: the mock server

`crates/xcloud/examples/mock_server.rs` is a local stand-in for the streaming
backend. It serves the GSSV REST API, answers the WebRTC offer with str0m,
streams a looping H.264 + Opus mock file, acknowledges the data-channel
handshake, logs controller input and shows a console dialog when you press
**Y**.

```sh
mise run mock
NIMBUS_AUTOSTREAM=home mise run mock
```

Debug environment variables:

| Variable | Effect |
|---|---|
| `NIMBUS_MOCK=<url>` | use a mock GSSV server, skip sign-in |
| `NIMBUS_AUTOSTREAM=home` | start streaming the first console automatically |
| `NIMBUS_SCREENSHOT=<png>[,<secs>]` | save a screenshot of the window after a delay |
| `NIMBUS_MUTE=1` | never open an audio device (implied by `NIMBUS_SCREENSHOT`, so screenshots are silent) |
| `NIMBUS_HOME=<dir>` | config/cache directory (default: platform config dir) |
| `NIMBUS_TAB=cloud\|settings\|doctor` | start on another tab |
| `NIMBUS_MOCK_BURST=<n>` | send mock video in bursts of n frames (default 1) |
| `NIMBUS_PLAYOUT_MS=<ms>` | target playout buffer, 0 disables it (default 50) |
| `RUST_LOG=info,nimbus=debug,xcloud=debug` | verbose stream, keyframe and protocol logging |

Logging redacts auth tokens, HTTP bodies, SDP/ICE candidate contents, and session IDs. A rotating log is written to the platform config directory under `logs/nimbus.log`; Settings → Export diagnostics writes the settings, renderer, controllers and recent log to a text bundle in `diagnostics/`. Panics are written to `logs/panic-<timestamp>.log` with the message and backtrace.

## Settings

| Setting | Notes |
|---|---|
| Interface scale | 90 / 100 / 110 / 125%; applies immediately, defaults to 100% for 1280×800 |
| Reduce motion | disables spinners and scroll animation |
| Resolution | 720p (`android`), **720p high bitrate** (`tizen`), 1080p (`windows`), **1080p high bitrate** (`tizen`) device profiles |
| H.264 profile | Main (default), High (experimental, falls back if the server doesn't offer it), Baseline |
| Max bitrate | `b=AS` cap for slow connections; Unlimited by default |
| Preset | Low latency (30 ms, mailbox, sharpening 0.25), Balanced (50 ms, mailbox, 0.35), Smooth (80 ms, V-Sync, 0.45) |
| Playout buffer | Off / 30 / 50 / 80 / 120 / 150 ms; `NIMBUS_PLAYOUT_MS` overrides it at stream start |
| Presentation | Low latency (mailbox when available, else V-Sync with one frame in flight), V-Sync (two frames, smoothest), Immediate (lowest latency, may tear) |
| Forced presentation FPS | Off (auto) / 24 / 30 / 40 / 60; decode continues, presentation is paced to the target |
| Upscaling | Off, or FSR1-style EASU + RCAS when the stream is smaller than the display; applies live |
| Sharpening | contrast-adaptive sharpening strength; RCAS strength when upscaling |
| Market language | locale used for the catalog/API |
| Start fullscreen | launch the window fullscreen |
| Zero-copy DMA-BUF | VA-API → Vulkan NV12 import with explicit producer/consumer fences; off by default on Linux, CPU transfer otherwise |
| H.264 decoding (Linux) | Hardware (VA-API, default) or Software (FFmpeg); applies on the next stream |
| Check for updates on start | optional GitHub release check; never installs automatically |
| Reset settings | restore defaults (does not sign out) |
| Stick deadzone | applies live |
| Audio buffer | 20/40/60/100 ms jitter target, applies next stream; output callback requests 5 ms, 48 kHz Opus with resampling when the device differs |

The stats overlay distinguishes presented, stream and target fps. It also
reports queue, decode, render (with surface wait) and present wait, plus
controller app-event→packet latency (last/avg/max, samples, coalesced,
dropped) and audio target/device/queue latency with underrun/overrun/xrun
counters. It shows
`display <hz> Hz` for the current renderer target. Nimbus does not try to force a compositor mode: on a Steam Deck use
Game Display settings to keep the panel at 60 Hz for a 30 fps source, and a
Vulkan frame-generation layer such as LSFG-VK sees the 30 unique presents and
can multiply them to 60/90. Nimbus has its own optional FSR1-style EASU +
RCAS pass; Gamescope's FSR is not required.

Settings and the account token are stored in the platform config directory
(`~/Library/Application Support/dev.nimbus.Nimbus` on macOS,
`~/.config/nimbus` on Linux). The token file is created with `0600`
permissions.

## Project layout

```
crates/xcloud   protocol library (no UI): auth, GSSV API, catalog, WebRTC session
                (str0m driver on a dedicated mio thread), input/control/message
                channel protocols, ICE/Teredo helpers, mock server example
crates/media    H.264 decoding (VideoToolbox + zero-copy Metal on Mac, FFmpeg/VA-API
                on the Deck, Media Foundation/OpenH264 on Windows) and pure-Rust Opus decoding
crates/nimbus   the app: winit window, gilrs controllers, cpal audio, wgpu renderer,
                egui UI
packaging/      macOS .app / DMG / release scripts, Linux/Steam Deck Docker build,
                Windows ZIP/release scripts
```

Threads: **main** (winit events; keyboard + controller state → network
thread), **gamepads** (blocks on gilrs, wakes main), **ui** (egui + wgpu, app
state), **xcloud-net** (WebRTC + data channels, woken instantly via
`mio::Waker`), **video-decode**, **audio**, and two tokio workers for HTTP.

```
mise.toml       toolchains, FFMPEG_DIR, tasks
scripts/        build-ffmpeg.sh (Deck build), install-deck.sh, mock-media.sh, mock.sh
```

## Status and limitations

* The protocol implementation follows Greenlight / xbox-xcloud-player and
  Better xCloud, and is validated against a real captured xCloud SDP answer
  and the local mock server. It hasn't been run against Microsoft's live
  servers yet. Run with `RUST_LOG=info,nimbus=debug,xcloud=debug` and open an
  issue with the log if something fails.
* Input protocol v7 (1-byte report type) and v8+ are both supported. The
  version is taken from the server's SDP answer.
* Streams recover from transport/network loss and app resume with automatic
  reconnect attempts at 1, 2, 4, 8, and 15 seconds. Exhausted retries show a
  controller-navigable Retry/Back screen; cancelling during connect stops the
  startup task and session. Auth expiry stops the stream, preserves the loaded
  library/tab, and resumes the same target after sign-in.
* Settings are written atomically; a crash during save leaves the previous settings intact. A UI-thread panic stops the app with a log path and an error dialog where the desktop provides one.
* Doctor system fixes (`pkexec`) require a policy agent; in Gaming Mode the
  request may need to be approved from Desktop Mode or after entering the
  administrator password.
* Settings → About & updates shows the build tag and commit. Manual checks read GitHub releases for `v0.1.0-deck.N`, verify `SHA256SUMS`, and only replace `~/Applications/nimbus` after explicit confirmation; the running stream is never restarted. Arriving builds take effect at the next launch. Release notes open in the browser.
* Not implemented yet: voice chat (microphone), touch controls, native
  mouse & keyboard input for xCloud titles, multiple accounts.
* No rumble: the controller library (gilrs) can't drive it on macOS.
  Controllers are read through IOKit HID (Mac) / evdev (Deck) with the SDL
  GameControllerDB mappings (Xbox, DualShock 4, DualSense, Switch Pro, …).
* The Settings screen shows an active `NIMBUS_PLAYOUT_MS` override. Advanced
  options are grouped separately; zero-copy and start-fullscreen are next-stream
  / next-launch settings, while playout, presentation, forced FPS, upscaling
  and sharpening apply live.
* Windows uses Media Foundation hardware H.264 decode when available, with
  bundled OpenH264 CPU fallback. Settings → Advanced can force software decode.
  Self-update is supported only for the Linux/Steam Deck build.
* The Steam Deck still uses FFmpeg (H.264 + VA-API only). The DMA-BUF import
  path requires `VULKAN_EXTERNAL_MEMORY_DMA_BUF` plus
  `VK_KHR_external_semaphore_fd`; when they are present the decoder imports one
  NV12 DRM-PRIME image and waits on the producer's sync file, and when they are
  absent or a map fails it transfers the frame to CPU memory. Startup logs name
  the exact missing feature, mapping error or import failure. DMA-BUF import
  has not been validated on Deck hardware in this build, so it is off by
  default on Linux; CPU transfer is the validated path. Set H.264 decoding to
  Software to avoid VA-API output without restarting the app.
* The pure-Rust VA-API option (`cros-codecs`) holds decoded frames until its
  reference buffer fills (up to ~4 frames, ~67 ms at 1080p60), so switching
  needs a patched low-latency output path and validation on real Deck hardware.
* Possible next steps: validate the zero-copy VA-API → Vulkan path on Deck
  hardware, HDR, Flatpak packaging.

Not affiliated with Microsoft. Xbox is a trademark of Microsoft Corporation.
