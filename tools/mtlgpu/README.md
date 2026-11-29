# mtlgpu: a Metal-like API over wgpu / WebGPU

The graphics half of [docs/WASM.md](../../docs/WASM.md): a small Metal-shaped API (devices, queues, buffers,
textures, libraries, render pipelines, command buffers, render encoders, a layer with drawables) implemented on
[wgpu](https://wgpu.rs), so the same logical commands render through Metal, Vulkan, D3D12 or (as WebGPU) a browser.
It does not depend on the arm64 translator; guests reach it through one host-call function with opaque handles.

```mermaid
flowchart TD
    G[arm64 guest: Metal-shaped calls, mtlgpu_guest.h] -->|svc #0x100: x16 = function, x0..x7 = args| R
    R[runtime: a64run = wasmtime + WASI, or any embedder] -->|hostcall func, args, GuestMemory| H
    H[mtlgpu::hostcall: ABI table, guest-pointer copies, handle checks] --> L
    L[mtlgpu::Gpu: handle tables, lifetimes, command recording] --> W[wgpu]
    W --> M[Metal: macOS]
    W --> V[Vulkan: Linux]
    W --> D[D3D12 / Vulkan: Windows]
    W --> B[WebGPU: browser]
```

## Design

- **Opaque handles.** Every object is a `u32` (0 = invalid) in a per-type table; the top 4 bits carry the kind, so
  a texture handle passed as a buffer is refused instead of aliasing. No native pointer, GPU address or wgpu object
  ever reaches the guest (unlike today's VKMTL path, whose `BUF_NEW` returns a real `gpuAddress`).
- **Explicit lifetimes.** Every `*_NEW` has a `RELEASE`; a released handle is refused (`E_INVALID_HANDLE`). Objects a
  recorded command buffer uses are retained by it (as in Metal), so a buffer may be released after encoding.
  `ENCODER_END` (endEncoding) consumes the encoder.
- **Guest memory only by copy.** Pointer arguments are guest addresses + lengths, copied through the `GuestMemory`
  trait (a64run: the WASM module's guest window, bounds-checked). Transfers are capped at 256 MB.
- **Errors, not panics.** Each failure is a negative code (`-E_*`) plus `LAST_ERROR` text; wgpu validation errors are
  caught with error scopes. Unsupported features return `E_UNSUPPORTED` with the reason.
- **Synchronisation.** `commit` = `Queue::submit`; `waitUntilCompleted` = `Device::poll(Wait{submission})`; `status`
  = poll + an `on_submitted_work_done` flag; `presentDrawable` = present after that command buffer's submit. No
  events/fences across queues yet.
- **Presentation.** The layer renders to the window surface when the embedder gave one, otherwise to a persistent
  offscreen texture that can be read back (tests, PNGs). With a window, a64run makes `nextDrawable` block up to 1 s
  like `CAMetalLayer` (wgpu reports the window occluded until macOS shows it).

## Host-call ABI

Function id in x16, arguments in x0..x7, `svc #0x100`, result in x0 (`>= 0` value/handle, `< 0` = `-error`). Floats
cross as their binary32 bit pattern in an integer register, so no FP register state is part of the ABI. The single
definition is `hostcall::TABLE`; `include/mtlgpu_guest.h` mirrors it (a test checks the ids), and
`mtlgpu-demo --abi-table` prints this table:

| id | name | args (x0..) | result |
|---|---|---|---|
| `0x0001` | `ABI_VERSION` | - | 1 |
| `0x0002` | `DEVICE_CREATE` | - | device handle |
| `0x0003` | `DEVICE_NEW_QUEUE` | device | queue handle |
| `0x0004` | `DEVICE_NAME` | device, dst_ptr, dst_cap | full name length (truncated copy) |
| `0x0005` | `LAST_ERROR` | dst_ptr, dst_cap | full message length (truncated copy) |
| `0x0006` | `RELEASE` | kind, handle | 0 |
| `0x0007` | `SUPPORTS` | feature (1 wgsl,2 msl,3 metallib,4 compute,5 window,6 frag textures,7 depth,8 indexed draw) | 0/1 |
| `0x0010` | `BUFFER_NEW` | device, length, init_ptr (0=zero), init_len | buffer handle |
| `0x0011` | `BUFFER_WRITE` | buffer, offset, src_ptr, len | 0 |
| `0x0012` | `BUFFER_READ` | buffer, offset, dst_ptr, len | 0 |
| `0x0013` | `BUFFER_LENGTH` | buffer | length |
| `0x0020` | `TEXTURE_NEW` | device, pixel_format, width, height, usage | texture handle |
| `0x0021` | `TEXTURE_REPLACE_REGION` | texture, src_ptr, bytes_per_row, x, y, w, h, src_len | 0 |
| `0x0022` | `TEXTURE_GET_BYTES` | texture, dst_ptr, bytes_per_row, x, y, w, h, dst_len | bytes written |
| `0x0023` | `TEXTURE_INFO` | texture, what (0 width,1 height,2 pixel format) | value |
| `0x0030` | `LIBRARY_NEW` | device, kind (0 wgsl,1 msl,2 metallib), src_ptr, src_len | library handle |
| `0x0040` | `PIPELINE_NEW` | library, vfn_ptr, vfn_len, ffn_ptr, ffn_len, color_pixel_format, layout_ptr, layout_len | pipeline handle |
| `0x0050` | `CMDBUF_NEW` | queue | command buffer handle |
| `0x0051` | `CMDBUF_COMMIT` | cmdbuf | 0 |
| `0x0052` | `CMDBUF_WAIT` | cmdbuf | 0 |
| `0x0053` | `CMDBUF_STATUS` | cmdbuf | 0 not enqueued, 2 committed, 4 completed |
| `0x0054` | `CMDBUF_PRESENT` | cmdbuf, drawable | 0 |
| `0x0060` | `ENCODER_NEW` | cmdbuf, color_texture, load_action, clear r, g, b, a (f32 bits) | encoder handle |
| `0x0061` | `ENCODER_SET_PIPELINE` | encoder, pipeline | 0 |
| `0x0062` | `ENCODER_SET_VERTEX_BUFFER` | encoder, buffer, offset, index | 0 |
| `0x0063` | `ENCODER_SET_FRAGMENT_TEXTURE` | encoder, texture, index | 0 |
| `0x0064` | `ENCODER_DRAW` | encoder, primitive, start, count, instances | 0 |
| `0x0065` | `ENCODER_END` | encoder | 0 (the encoder is consumed) |
| `0x0066` | `ENCODER_SET_VIEWPORT` | encoder, x, y, w, h, znear, zfar (f32 bits) | 0 |
| `0x0070` | `LAYER_SET_SIZE` | width, height | 0 |
| `0x0071` | `LAYER_INFO` | what (0 width,1 height,2 pixel format,3 has window surface) | value |
| `0x0072` | `LAYER_NEXT_DRAWABLE` | - | drawable handle (`E_STATE`: no drawable now, skip the frame) |
| `0x0073` | `DRAWABLE_TEXTURE` | drawable | new retained texture handle (release it) |

The pipeline layout blob is little-endian u32s: `fragment_texture_count, buffer_count, {stride, step (0 vertex,
1 instance), attr_count, {format, offset, location} x attr_count} x buffer_count`.

## Metal compatibility matrix

Supported = implemented and exercised by a test or run listed below. Nothing else is claimed.

| Metal API | status | notes |
|---|---|---|
| `MTLCreateSystemDefaultDevice`, `newCommandQueue`, `name` | supported | one wgpu device per `Gpu` |
| `newBufferWithLength/Bytes`, `contents` write/read, `length` | supported | writes via `queue.write_buffer`, ordered before later commits; reads map a staging copy |
| `newTextureWithDescriptor` 2D, RGBA8/BGRA8 (+sRGB), shader-read / render-target usage | supported | other formats, mipmaps, arrays, 3D, MSAA: `E_UNSUPPORTED` |
| `replaceRegion`, `getBytes` | supported | `getBytes` of a window drawable: unsupported (not CPU readable) |
| `newLibraryWithSource` (WGSL) | supported | MSL source and metallib bytes: `E_UNSUPPORTED` (see [mtlshader](../mtlshader/README.md)) |
| `newRenderPipelineState` (vertex + fragment function, one color attachment, vertex descriptor) | supported | no depth/stencil, blending, MSAA, multiple attachments |
| render pass: clear/load, `setRenderPipelineState`, `setVertexBuffer`, `setFragmentTexture`, `setViewport`, `drawPrimitives` | supported | no index buffers, no `setVertexBytes`, no scissor, no depth state |
| `commit`, `waitUntilCompleted`, `status` | supported | no completion handlers, no `MTLSharedEvent`/fences |
| `CAMetalLayer` `nextDrawable`, `presentDrawable` | supported | window surface or offscreen |
| compute pipelines and encoders, blit encoders, heaps, argument buffers, indirect commands, events, counters | unsupported | |

## Verified here (macOS 27.2, Apple M3 Max, wgpu 30 on Metal, 2026-11-27)

- `cargo test --release`: 8 tests pass: RGBA8/BGRA8 triangle with pixel checks (PNG in `target/`), buffer/texture
  round trips, fragment texture sampling, offscreen present, the same scene driven only through `hostcall()`, bad and
  released handles returning errors, header/table ids agreeing.
- `mtlgpu-demo --frames 120` (window, vsync): 120 frames, 8.3 ms average frame (the 120 Hz display), RSS 93 MiB;
  `--headless`: 120 frames, 0.45 ms p50; all objects released at exit.
- An arm64 Mach-O guest translated to WebAssembly drew the triangle through `svc #0x100` (tools/a64run, `test.sh`):
  offscreen with pixel checks and in a window (120 frames).
- `mtlgpu-bench` (headless):

| measurement | n | p50 (us) | avg (us) | p95 (us) |
|---|---|---|---|---|
| frame 512x512: nextDrawable, 1 draw, present, commit, wait | 500 | 351.5 | 427.3 | 594.0 |
| submit + wait of an empty command buffer | 500 | 20.5 | 22.1 | 31.9 |
| encode + commit 1 draw (no wait) | 500 | 20.4 | 47.9 | 160.0 |
| buffer_new 64 KiB (+ release) | 200 | 18.2 | 19.7 | 30.1 |
| texture_new 256x256 RGBA8 (+ release) | 200 | 4.2 | 4.8 | 5.8 |
| library (WGSL) + render pipeline (+ release) | 20 | 60.6 | 74.3 | 86.0 |
| buffer_write 4 MiB + flush (5.3 GB/s) | 20 | 785.9 | 999.4 | 1786.0 |
| texture replaceRegion 4 MiB + flush (6.4 GB/s) | 20 | 661.0 | 749.3 | 914.2 |
| buffer_read 4 MiB, staging map (6.0 GB/s) | 20 | 696.8 | 758.8 | 1197.6 |

RSS 15 MiB after device init, 94 MiB at the end of the bench. The pipeline time is low enough that the Metal driver
probably cached the compiled shaders [inference].

## Build

`cargo build --release`, `cargo test --release`, `cargo run --release --bin mtlgpu-demo -- [--headless] [--frames N]`,
`cargo run --release --bin mtlgpu-bench`.

- **macOS**: Xcode command line tools; Metal backend. Verified.
- **Linux**: a Vulkan driver (Mesa or vendor) and its loader (`libvulkan1`); X11 or Wayland dev libraries for winit
  (`libx11-dev`, `libxkbcommon-dev`, `libwayland-dev`). Not run: this machine has only the aarch64-apple-darwin Rust
  standard library.
- **Windows**: MSVC toolchain; D3D12 or Vulkan backend. Not run.
- **Browser**: wgpu's WebGPU backend on `wasm32-unknown-unknown` (`wasm-bindgen`), with the surface from a canvas.
  Not built: no wasm32 Rust target here; `pollster::block_on` and `Device::poll(Wait)` have to become async in a
  browser (a guest's `waitUntilCompleted` must yield to the event loop: JSPI or an asyncify'd runtime).

## Limitations and next steps

1. Shaders: WGSL only. Metal guests compile MSL to AIR; reaching WGSL needs a WebGPU lowering in the AIR translator
   (mtlshader shows where naga stops).
2. Compute and blit encoders, depth/stencil, blending, index buffers, events: the next API surface UIKit/CoreAnimation
   need; the VKMTL command list (`host/metalhostd/vkmtl_proto.h`, 46 commands) is the checklist.
3. Zero-copy: buffers are copied in; the browser has no way to alias host memory into GPU buffers, so a guest's
   shared IOSurface-backed memory becomes explicit uploads.
4. Asynchronous completion (handlers, `MTLSharedEvent`) and multiple queues.
