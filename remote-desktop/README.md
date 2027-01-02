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

- `screen.cover` (macOS and Windows 10 2004 [build 19041] or later) lets the host send `rd.cover` for the whole machine. Each successful request replaces the previous image, clock, hint, allowed rectangles and shortcuts, and `lockIfHostGone` setting. Send `{"type":"rd.cover","id":7,"on":false}` to remove it. Wait for `rd.cover.result` with the same ID before streaming. Check `ok`, `displays` and `inputBlocked` separately, including on subsequent `rd.cover.state` updates. A failed image falls back to black and sets `imageFailed` in the result. While covered, `rd.localInput` reports only `move` or `press`, at most once a second for each. Keys and mouse buttons already held when blocking starts can be released without reporting activity. A drag already in progress is suppressed until release. The helper creates panels and installs input hooks only on request.
  - On a locked Mac, the image stays up until the lock screen fills every covered display and the animation settles. The helper replies with `rd.cover.result` after removal, which can take just over five seconds if the lock screen never appears.
  - Windows omits this capability if it cannot verify the OS build. Send `passRects` in physical pixels relative to the virtual desktop's primary display origin. Coordinates can be negative to the left or above it. Use the display IDs from the latest `rd.probe.result`. IDs can change when outputs are connected or removed.
  - Each Windows panel verifies [capture exclusion](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-setwindowdisplayaffinity) before appearing. Only visible host windows that overlap a `passRects` rectangle and match its width and height within two physical pixels are kept above the cover. Send the disconnect bar's bounds to keep it accessible. With no rectangles, no host window is exempt. If another window remains above the cover for two checks after reordering, `ok` becomes `false`. The panel stays up and its ID remains in `displays`. The helper checks again every 250 ms and reports recovery.
  - The taskbar was below the panel in the hosted test. Start, notifications, Task View, exclusive full-screen games and other system surfaces can appear above it. The panel cannot cover the [secure desktop](https://learn.microsoft.com/windows/security/application-security/application-control/user-account-control/how-it-works) used for sign-in and some UAC prompts. Do not rely on it to hide the dimmed background.
  - Pointer movement, volume keys, permitted shortcuts and clicks in `passRects` remain available. Windows can handle touch, pen and multi-finger gestures outside the keyboard and mouse hooks. Touch input can operate windows underneath the cover. Check `inputBlocked` when an elevated window comes to the foreground or a hook fails. The owner can disconnect from the host bar or lock the workstation. With `lockIfHostGone`, the helper checks for a confirmed session lock after EOF or `quit`. If policy prevents locking, it also requests display sleep and releases the desktop within ten seconds.
- `rd.ready` carries `protocolVersion` and `capabilities`, the names of what the binary can do beyond protocol 4. An app sends nothing beyond protocol 4 that is not named there, and an app that does not read the field is served as before. Names are never renamed or dropped.
- `capture.pause` lets native Mac capture report changes on `rd/control`. On `capture.paused`, the host pauses video and input. The helper waits for a stable desktop or a lock screen covering every display. It then starts a new stream and sends a complete picture with fresh decoder configuration. `capture.resumed` identifies the first picture by `seq` and reports `locked`, `displayId` and `displayIndex`.
  - After five attempts or 30 seconds, the helper retries every 15 seconds while the source is ready. The same pause and waiting notice cover these retries. Display sleep, lock transitions and unknown states suspend retries. The synthetic video source omits this capability.
- `audio.capture` lets the host open one shared `rd/audio` stream on macOS 13 or later and Windows. Open it on demand with `{"viewerId":"…","v":1}` in the stream metadata. The helper encodes system output as stereo Opus at 48 kHz in 20 ms packets. The host cancels the stream when the last listener leaves.
  - Audio has its own capture source and flow control. Video pauses, restarts and retries leave an open audio stream in place. The OS can suspend or end audio capture independently. A native audio error ends only the audio stream. After a gap, the first packet sets bit 0 of the flags byte.
- `audio.mute` accompanies `audio.capture`. The host supplies its private data directory in `YUYU_RD_DATA_DIR` and sends `{"type":"rd.audio.mute","on":true}` on stdin after opening the shared audio stream. Send `false` when the last request ends. Replies and changes on stdout are `{"type":"rd.audio.mute.state","state":"on"}` (`on`, `off`, `local`, `unsupported`). A local change cancels the request. Windows reports `off` until a whole new frame confirms loopback on the same output. After 300 ms of silence it restores the output. Only two consecutive trials with sound returning within 200 ms of restoration yield `unsupported`. Capture end and EOF release the mute. Startup also checks `audio-mute.json` for interrupted restores.
  On macOS an unconfirmed mute that still reads unchanged gets a 30-second observation window, including after restart. New requests stay off until it settles. Volume changes are preserved. During this window a local mute of the pending channel is indistinguishable from a late write and will also be undone.
  On Windows the silence check applies only during a trial. After validation a pause in speech keeps the mute. Reopening capture or changing endpoints releases it and reports `off` until fresh audio validates the new route.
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
- CMake for the bundled Opus encoder
- Node.js 22+
- macOS: Xcode Command Line Tools (`xcode-select --install`); for `--universal`, install both `aarch64-apple-darwin` and `x86_64-apple-darwin` targets via `rustup`.
- Windows: MSVC C++ Build Tools and the Windows SDK (`rc.exe` embeds the fish icon and file properties).

### Commands

```sh
# Run Rust workspace unit tests (protocol, Stream Bus, ABR, OpenH264, JPEG, and macOS VideoToolbox smoke test)
(cd remote-desktop && cargo test --workspace)

# Check Windows cover rules on any platform without opening windows.
# The Windows workflow separately opts into live tests on a GitHub-hosted runner.
(cd remote-desktop && mkdir -p target && rustc --test src/platform/windows_cover_rules.rs -o target/cover-rules && target/cover-rules)

# Check macOS cursor recognition and PNG encoding without changing the system cursor
(cd remote-desktop && mkdir -p target && swiftc -O -parse-as-library native/macos/{KettuRDBridge,CoverLock,CaptureState,CoverInput,CoverFilters,CoverPanel,ScreenCover,CursorTests}.swift -o target/cursor-tests && target/cursor-tests)

# Check cover input rules and throttling without opening a window.
# The remote-desktop-mac workflow separately opts into live tests on a hosted Mac.
(cd remote-desktop && mkdir -p target && swiftc -O -assert-config Debug -parse-as-library native/macos/{KettuRDBridge,CoverLock,CaptureState,CoverInput,CoverFilters,CoverPanel,ScreenCover,CoverTests}.swift -o target/cover-tests && target/cover-tests)

# Build host release binary (+ isolated macOS Yuyu Code Remote Desktop.app helper bundle on macOS)
node remote-desktop/build.mjs remote-desktop/out --app-bundle

# Build universal macOS release binary (arm64 + x86_64)
node remote-desktop/build.mjs remote-desktop/out --universal --name yuyu-remote-desktop-darwin-universal --app-bundle

# Run end-to-end integration tests against the compiled binary
KETTU_RD_BIN=remote-desktop/out/yuyu-remote-desktop node --test test/remote-desktop.test.mjs
```

## License

[AGPL-3.0](./LICENSE) (native binary crate `yuyu-remote-desktop` and its workspace crates are licensed under `AGPL-3.0-only`).

The binary links Cisco's OpenH264 and Opus from source. `THIRD_PARTY_NOTICES.md` includes their licenses and those of the Rust crates. Run `yuyu-remote-desktop --licenses` to print the notices. After a change to `Cargo.lock`, regenerate them with `node remote-desktop/scripts/third-party-notices.mjs` and verify the list with `node remote-desktop/scripts/third-party-notices.mjs --check`.
