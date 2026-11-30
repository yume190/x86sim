# a64view

A native desktop window for an a64sim guest's SimFramebuffer frame ring. It can start a command or attach to a booted device, and displays the newest BGRA frame with winit and softbuffer. Input goes to paint's stdin or the device's SimulatorHID socket. No browser, GPU API, or futex is required.

## Build

```sh
cd tools/a64view
cargo build --release
```

This crate has its own Cargo workspace and lockfile. Use a current stable Rust toolchain (Rust 1.82 or newer). On Linux, a working X11 or Wayland desktop and its development libraries are needed by the windowing dependencies; for example, Debian/Ubuntu provide `pkg-config`, `libwayland-dev`, `libxkbcommon-dev`, `libx11-dev`, and `libx11-xcb-dev`. macOS uses the normal Xcode command-line tools; Windows uses the normal Rust desktop toolchain.

## View an iOS device

```sh
tools/a64view/target/release/a64view --device /path/to/device --scale 0.27
```

This reads `<device>/simfb.ring` and connects to `<device>/data/simhid.sock` on the first input. backboardd must be running. Socket symlinks are resolved before connecting. An input error is printed without stopping the guest. Attaching does not own or stop the boot process when the window closes.

To start the guest as the viewer's child, append `-- <command> [args...]`, passing the same device directory to a64sim. Closing the window then kills and reaps only that child PID.

- Click/drag sends normalized touchscreen events. Starting within 2% of an edge marks system gestures, including a swipe up from the bottom.
- Home, F1, or Cmd+Shift+H sends a Home button down/up pair on key press/release. Losing focus releases active touches and Home.
- ASCII keyboard text, Backspace and Escape are sent as HID keys; non-ASCII IME text is currently unsupported by this transport.
- Device input currently uses Unix sockets on macOS/Linux. Windows device input is not implemented; paint's stdin mode remains portable.

## Run the paint demo

Run these commands from the repository root. First build a64sim and the repository's arm64 SimFramebuffer framework. The example below assumes the framework is already at `host/simfb/arm64/SimFramebuffer.framework/SimFramebuffer`.

Build `paint` for the **guest's arm64 iOS simulator**, regardless of the host's CPU. The flags match `tools/a64sim/tests/build.sh`, including disabling pointer authentication. On Linux, set `SDK_IOS` to the downloaded iPhoneSimulator SDK (`build/linux-env.sh` configures the repository's toolchain). On macOS, the fallback below selects the installed simulator SDK for comparison testing:

```sh
SDK=${SDK_IOS:-$(xcrun --sdk iphonesimulator --show-sdk-path)}
mkdir -p tools/a64sim/target/demo
${CC:-clang} -isysroot "$SDK" \
  -target arm64-apple-ios17.0-simulator \
  -Xclang -target-feature -Xclang -pauth -fuse-ld=lld \
  -O1 -fblocks tools/a64sim/demo/paint.c \
  -framework CoreGraphics -framework CoreText \
  -framework CoreFoundation -framework IOSurface \
  -o tools/a64sim/target/demo/paint
```

Then launch the viewer and guest together:

```sh
RR="$PWD/runtimes/ios-27.2-24B8117-arm64/RuntimeRoot"
RING="${TMPDIR:-/tmp}/a64view-paint.ring"
tools/a64view/target/release/a64view --ring "$RING" --scale 0.75 -- \
  tools/a64sim/target/release/a64sim --root "$RR" \
  tools/a64sim/target/demo/paint \
  host/simfb/arm64/SimFramebuffer.framework/SimFramebuffer "$RING"
```

`a64view [--ring <path>] [--scale <factor>] -- <command> [args...]` preserves the command's arguments, inherits its stdout/stderr, and sets `SIMFB_RING` for it. The default ring is `a64view-<viewer-pid>.ring` in the OS temporary directory; the chosen path and child PID are printed on stderr. Paint takes its ring path as an explicit argument, so pass the same path to both commands. Ring files are left available for inspection after exit.

`--scale` is logical window points per frame point, defaulting to 1. The OS display scale converts that size to physical pixels. Resizing preserves the frame's aspect ratio with dark letterboxing; mouse coordinates are transformed through that same viewport into unscaled frame points with a top-left origin. For paint, one frame pixel is one input point.

- Left mouse down/move/up sends `d X Y`, `m X Y`, and `u`; movement is sent during a drag. Click the palette to change colors.
- Keyboard text and IME commits send `k TEXT`; Backspace sends `b`; Escape sends `c` (clear). Control characters cannot inject extra protocol commands.
- Losing focus releases an active drag. Closing the window kills and reaps only the child PID. A child exit closes the viewer and propagates its exit status.

The transport is isolated in `src/input.rs`; device mode implements the protocol in `docs/protocols/SIMHID.md`.

## Ring and platform behavior

The viewer maps SFBR version 1 or 2 files read-only with memmap2. It converts little-endian BGRA to softbuffer's `0x00RRGGBB` format, reuses frame buffers, and checks the slot sequence after copying to reject overwritten frames. It remaps files replaced by the producer, including an old ring left at the same path by a previous run. As with the existing ring reader, the producer must replace a ring rather than truncate a file that readers have mapped.

Polling follows the monitor's reported refresh rate, limited to 30–240 Hz, with a 60 Hz fallback. Frames are redrawn when the sequence changes or the window needs repainting. The version-2 Linux futex wake is deliberately not used.

The windowing and paint transport use portable dependencies: winit and softbuffer select AppKit on macOS, X11/Wayland on Linux, and Win32 on Windows. Device input additionally uses `std::os::unix::net::UnixStream` on Unix hosts. Available monitor information, focus policy, compositor scheduling, and IME details depend on the desktop environment.

| Host | CPU | Status |
| --- | --- | --- |
| macOS 27.2.1 | arm64 | Release build and native paint window verified, with Rust 1.98.1 |
| macOS | x86_64 | Intended by the portable dependencies; not built or run here |
| Linux, X11/Wayland | arm64, x86_64 | Intended by the portable dependencies; not built or run here |
| Windows, Win32 | arm64, x86_64 | Intended by the portable dependencies; not built or run here |

Linux x86_64 and Windows arm64 dependency resolution was checked with `cargo tree --target`; this does not establish that those targets compile. The guest runtime and paint remain arm64 on every host.

## Input verification

For an integration probe that does not control the user's desktop, set `A64VIEW_TEST_INPUT` to a nonexistent inbox path before launching the viewer. After the guest is ready, atomically rename a UTF-8 file containing one or more input lines into that path. The viewer consumes and removes it, sends each event through the same `Input::send` used by window events, and prints `input-to-frame ... ms` after observing a newer frame. Put a gesture's paired events in the same file so a delayed harness cannot leave a touch pressed. `u` does not itself publish a frame; `close` exits through the same event-loop shutdown used on window close. Mouse/keyboard window input is ignored while this explicit probe mode is enabled, and no OS input events are posted.

In device mode, the probe uses the same pixel coordinates as the frame. A file containing `d 1025 1270` followed by `u` taps that point; `home-down` followed by `home-up` presses Home. The next input is consumed even if the preceding event has not produced a frame, since a touch or button press may only change the UI after release. When testing a restarted device, also verify the frame ring's producer PID belongs to the new backboardd before sending input; its old frame may still be visible during boot.

Device-mode verification on the arm64 Mac captured a real SpringBoard home screen in the native window. A real Unix socket check verified pixel normalization, edge marking, paired touch/Home messages and ASCII key encoding. The guest's simhid log also recorded touch down/up and Home down/up sent through the viewer probe. App activation and returning from an app remain under verification; receiving the HID messages alone does not establish that flow.

On the arm64 Mac, the downloaded iOS 27.2 runtime rendered the 480×800 paint UI in a native window at `--scale 0.75` on a HiDPI display. The probe verified blue and red strokes by exact ring pixels (BGRA `[230,120,33,255]` and `[54,56,230,255]`), typed `Native GUI`, backspaced the final character, appended `!`, and verified that clear removed the strokes and text. Window and ring captures showed the resulting `Native GU!` text and both colored strokes. Closing through the probe killed and reaped the child; a separate child exiting with status 7 made the viewer exit with status 7 before any ring appeared.

For 10 input events after the demo's warm-up, measured time from `Input::send` to the viewer observing/copying the resulting frame was **8.864–9.754 ms, median 9.309 ms**. This includes the viewer's polling delay and frame copy; it does not measure physical keyboard/mouse latency or display scan-out. A separate observer measured inbox-file publication to ring publication at 7.352–16.610 ms (median 10.697 ms), which also includes waiting for the viewer to consume the inbox. Generated verification artifacts are in `target/verification/paint-window.png`, `paint-ring.png`, and `input-results.json`.

Native event delivery, IME composition, and desktop behavior on Linux/Windows remain unverified. The repeatable latency and pixel checks above use the shared input module's probe mode.
