# Single-app handoff (2026-12-02)

State of the UIKit / SwiftUI counter apps on a64sim and what is missing for a64web (the browser build). Details and
numbers: docs/WASM.md ("Single app on wasmtime"), tools/a64web/README.md.

## Apps

`build.sh <out dir>` builds `SingleApp.app` (UIKit counter, `com.x86sim.singleapp`);
`SINGLEAPP_LIFECYCLE=swiftui build.sh <out dir>` builds the `@main App` / `WindowGroup` variant
(`com.x86sim.singleapp.swiftui`). The ones tested were built on a Mac with Xcode's Swift and the iOS 27.2 simulator SDK
(`SWIFTC`, `SDK_IOS` overrides, `-O`), not with the Linux toolchain; rebuild them with build.sh. No built binaries are
committed.

## Browser (a64web) on Windows

- Needs a Chromium with WebAssembly memory64, tail calls, SIMD128 and exception handling. Tested: Chromium 148/150
  headless on macOS. Windows Chrome / Edge: not tested.
- Needs Apple's iOS 27.2 runtime (RuntimeRoot) on the machine that runs `tools/a64web/serve.py` (127.0.0.1 only).
  `runtime-fetch.py` needs `ipsw` and 7-Zip; on Windows this is untested.
- Start: `python3 tools/a64web/serve.py --root <RuntimeRoot> [--port 8000]`, then open http://127.0.0.1:8000/.
  `node tools/a64web/test.mjs http://127.0.0.1:8000/` checks the page's eight programs against the recorded output.
- Rebuilding the translator (`tools/a64web/translator/build.sh`) needs wasi-sdk 34, wasm-tools, cmake, ninja, boost
  headers and the dynarmic submodule; untested on Windows. `tools/a64web/build/` is gitignored; its two wasm files
  (`a64translate.wasm`, `a64helpers.wasm`) do not depend on the host OS and can be copied between machines.

## What the browser cannot do yet

The two apps need UIKit's scene lifecycle: launchd_sim, SpringBoard (FrontBoard), backboardd, lsd, installd and more.
On wasmtime that is the 16-service setup in docs/WASM.md. a64web has none of it (no launchd boot, no IOKit registry, no
dyld snapshot); it runs single programs (hello, cgdraw, simfb, ...). Missing, in order: translation cache (OPFS), dyld
snapshot (dsnap.rs), IOKit (iokit.rs), the launchd_sim boot flow.

## Measured on wasmtime (macOS arm64), for comparison

| | main -> view appeared | Apple simulator | tap -> new frame |
|---|---|---|---|
| UIKit | 1.96 s | 98 ms | 909 ms |
| SwiftUI | 2.72 s | 198 ms | 1058 ms |

LaunchServices store ready 137-180 s after start on every boot (cause not found).
