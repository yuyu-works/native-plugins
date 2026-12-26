# Remote Desktop (`sh.kettu.remote-desktop`)

Official Tier 3 native remote desktop engine plugin for [Yuyu Code](https://code.anzhiyu.com) on macOS and Windows.

Streams multi-display desktop video over Yuyu Code's local `0600` binary Stream Bus (`KS` v1) using hardware H.264 encoding (macOS async VideoToolbox and Windows Media Foundation, with live-bitrate OpenH264 software and baseline JPEG fallbacks), adaptive 4-tier bitrate/resolution scaling (`smooth`, `auto`, `crisp`, `native`) with queueing-delay BWE pacing, deadline frame scheduling with tail-frame flush and 300 ms static-frame quality refinement, zero-frame static-screen idle suspension, local cursor separation, and decoupled native pointer, wheel, keyboard, and Unicode IME input injection.

## Architecture

- **`crates/rd-protocol`**: 24-byte Big-Endian `rd/video` frame framing, ISO/IEC 14496-15 `avcC` + 4-byte BE length-prefixed AVCC conversion, 4-byte BE length-prefixed UTF-8 JSON `rd/control` messages (including extended `video.ack` timing/byte fields and `session.stats` telemetry), and stdio JSON-line control messages (`protocolVersion = 4`).
- **`crates/rd-ipc`**: Line-delimited stdio transport and async local Stream Bus client (Unix Domain Socket on macOS, Named Pipe on Windows) with 32-byte raw token handshake, zero-copy `Bytes` 256 KiB chunking, race-free credit wakeups, and per-stream `CREDIT` flow control.
- **`crates/rd-abr`**: 4-tier quality profiles, fast stride-aware pixel dirty detection, rolling 10 s `min_rtt` queueing-delay congestion control, byte-level BWE pacing with a frame window that follows the round trip (4 to 32 frames), decoupled resolution-only decode scaling, and post-encode-only IDR recovery.
- **Input (`src/input_tracker.rs`, `src/mac_input.rs`)**: One record of the keys and mouse buttons viewers hold, for both systems. A shortcut presses its modifiers and lets go of them again, and whatever is still held is released when a viewer disconnects, leaves, loses focus or becomes read-only. On macOS every event names the modifiers held at that moment, because the system takes the flags of the last event posted for them.
- **macOS Backend (`native/macos/KettuRDBridge.swift`)**: Embedded native Swift bridge using zero-copy `ScreenCaptureKit` (`CVPixelBuffer` handoff, `SCStreamFrameInfo.dirtyRects`, local cursor mode), truly asynchronous low-latency `VideoToolbox` (zero B-frames, `EnableLowLatencyRateControl`), `ImageIO`, `CoreGraphics` (`CGEvent` + `CGEventKeyboardSetUnicodeString`), and TCC permission probing/requesting. The client packages the binary inside an isolated `Yuyu Code Remote Desktop.app` helper bundle (`CFBundleIdentifier = com.anzhiyu.yuyucode.remote-desktop.helper`, `LSUIElement = true`).
- **Windows Backend (`src/platform/windows.rs`)**: Official `windows` bindings using `IDXGIOutputDuplication` multi-monitor capture with `next_due` pixel gating, `GetFrameDirtyRects`, and `GetFramePointerShape` cursor state, Windows Media Foundation hardware H.264 MFT (`CODECAPI_AVLowLatencyMode`, automatic NVENC / Quick Sync / AMF selection) with SIMD scaling/CSC (`fast_image_resize` + `yuvutils-rs`) and OpenH264 fallback, `SendInput` (absolute virtual desktop, relative trackpad, wheel, W3C keycodes, and atomic UTF-16 `KEYEVENTF_UNICODE`), foreground UIPI integrity checking with a notice when the restriction ends, and closing an unprotected screen saver that hides the desktop from a controlling viewer (`src/platform/windows_saver.rs`).

## Talking to older and newer apps

- `rd.ready` carries `protocolVersion` and `capabilities`, the names of what the binary can do beyond protocol 4. An app sends nothing beyond protocol 4 that is not named there, and an app that does not read the field is served as before. Names are never renamed or dropped.
- `input.clicks`: a `mouseButton` event may say in `clicks` which click in a row it is, 1 to 9, and macOS and Windows are made to count the same. A value outside of that is taken for none. Without it, every press is a first click on macOS and Windows counts by itself, as before; the binary does not count by time, because older apps send a `doubleClick` on top of the two presses of a real one.
- `input.sideButtons`: macOS and Windows accept `back` and `forward` as `mouseButton.button` values. Held side buttons are released along with the other buttons when control ends.
- `input.zoom`: macOS accepts native magnification gestures, for example `{"kind":"zoom","phase":"change","amount":0.05,"x":0.5,"y":0.5}`. Send `begin` and `end` with zero amount. Each `change` gives the fractional change for that event (0.05 zooms in 5%, -0.05 zooms out 5%). As with `wheel`, omit both coordinates to use the current pointer position. A missing `begin` is supplied before the first change. Releasing all inputs, switching to view mode or disconnecting ends an open gesture. Windows ignores `zoom`.
- `cursor.image`: sessions that request `cursorImages: true` in `session.start` receive each custom cursor PNG once, before its first `cursor.state` reference. The 16-digit lowercase hex ID covers the image and hotspot. Width, height and hotspot are in points. The base64 PNG is 1x or 2x, with a limit of 128 points per side and 48 KiB per framed message. Every state retains a compatible `shape`. Standard cursors and sessions without the opt-in omit `image`.
- `video.rate`: on `rd/control`, send `{"type":"video.rate","bitrateBps":3200000,"fps":30}` to set the video rate within the current preset's limits (minimum 200 kbps). Zero fps stops encoding. Send `{"type":"video.rate"}` to return to automatic control. Without this command, sessions use the original adaptive controller. Quality changes, display switches and `video.pause` preserve the choice.
- A `rd/control` message the binary does not know, or one with a value it does not know, is passed over and logged. Only a `session.start` it cannot read closes the channel, so that the viewer is told at once.
- A handshake whose protocol version the binary does not speak is answered with `{"type":"rd.error","code":"protocol_unsupported","min":4,"max":4}`, and the process ends.
- The protocol version goes up only when an older side cannot be served at all. `PLUGIN_MIN_PROTOCOL_VERSION` and `PLUGIN_PROTOCOL_VERSION` match `minProtocolVersion` and `maxProtocolVersion` in `native-plugin.json`.

## Build & Test

### Prerequisites

- Rust stable toolchain (`rustc` / `cargo`)
- Node.js 22+
- macOS: Xcode Command Line Tools (`xcode-select --install`); for `--universal`, install both `aarch64-apple-darwin` and `x86_64-apple-darwin` targets via `rustup`.
- Windows: MSVC C++ Build Tools and the Windows SDK (`rc.exe` embeds the fish icon and file properties).

### Commands

```sh
# Run Rust workspace unit tests (protocol, Stream Bus, ABR, OpenH264, JPEG, and macOS VideoToolbox smoke test)
(cd remote-desktop && cargo test --workspace)

# Check macOS cursor recognition and PNG encoding without changing the system cursor
(cd remote-desktop && mkdir -p target && swiftc -O -parse-as-library native/macos/KettuRDBridge.swift native/macos/CursorTests.swift -o target/cursor-tests && target/cursor-tests)

# Build host release binary (+ isolated macOS Yuyu Code Remote Desktop.app helper bundle on macOS)
node remote-desktop/build.mjs remote-desktop/out --app-bundle

# Build universal macOS release binary (arm64 + x86_64)
node remote-desktop/build.mjs remote-desktop/out --universal --name yuyu-remote-desktop-darwin-universal --app-bundle

# Run end-to-end integration tests against the compiled binary
KETTU_RD_BIN=remote-desktop/out/yuyu-remote-desktop node --test test/remote-desktop.test.mjs
```

## License

[AGPL-3.0](./LICENSE) (native binary crate `yuyu-remote-desktop` and its workspace crates are licensed under `AGPL-3.0-only`).

The binary compiles Cisco's OpenH264 from source and links it in, under its BSD-2-Clause license. `THIRD_PARTY_NOTICES.md` holds that license and those of the Rust crates the binary is built from, and `yuyu-remote-desktop --licenses` prints it. After a change to `Cargo.lock`, rewrite it with `node remote-desktop/scripts/third-party-notices.mjs`; `node --test test/remote-desktop-notices.test.mjs` fails until then.
