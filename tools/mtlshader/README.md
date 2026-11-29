# mtlshader: can a real metallib shader run on WebGPU?

The shader-translation experiment of [docs/WASM.md](../../docs/WASM.md). Shaders compiled by Apple's own toolchain
into `.metallib` go through x86Sim's AIR translator (`external/metal2vulkan`, crate `metal2vulkan`: AIR -> SPIR-V),
then naga (SPIR-V -> WGSL), and are **executed on wgpu**; the outputs are compared with hand-written WGSL that does
what the MSL does. `mtlshader-report` runs every step and prints the matrix below.

## Run

```sh
git submodule update --init external/metal2vulkan        # pinned f0aab404
scripts/build-metallib.sh                                # shaders/*.metal -> target/metallib/*.metallib
cargo run --release --bin mtlshader-report               # the matrix; exit 1 if an expected-good step fails
cargo run --release --bin mtlshader-diag                 # the WGSL each path produces
```

`build-metallib.sh` runs `xcrun metal` / `xcrun metallib`. On Linux the same two tools come from Apple's Metal
toolchain fetched by `build/metal-toolchain.py` (not run for this experiment: the metallibs here were built on a Mac).
The submodule's nightly `rust-toolchain.toml` is not used; stable cargo 1.98.1 builds it.

## Results (Apple M3 Max, wgpu 30 on Metal, naga 30; measured 2026-11-27)

| path | step | result | detail |
|---|---|---|---|
| A | real metallib (`xcrun metal` + `metallib`) | pass | triangle.metallib 6978 B, add.metallib 3757 B |
| ref | hand-written WGSL triangle / buffer add on wgpu | pass | center pixel `[64,128,191,255]`; 256 sums correct |
| A | metal2vulkan render pipeline, `moltenvk-m3` profile (has bufferDeviceAddress + shaderInt64) | pass | SPIR-V for both stages |
| A | `tri_vertex` SPIR-V -> naga | **fail** | `unsupported capability PhysicalStorageBufferAddresses` (vertex fetch through a device address) |
| A | `tri_fragment` SPIR-V -> naga -> WGSL (validated) | pass | 16 lines |
| A | **translated `tri_fragment` executed on wgpu** | **pass** | center pixel `[64,128,191,255]`, identical to the hand-written reference |
| A | profile without bufferDeviceAddress/shaderInt64 (what WebGPU can report), default policy: `buf_add` | **fail** | `Unsupported { feature: IdentityDomains, needs: BufferDeviceAddress or ShaderInt64 }` |
| A | same profile + `DevicePolicy::RESIDENT_TABLES`: `buf_add` | pass | SPIR-V without BDA; buffers as set-0 storage buffers; 72-byte push range |
| A | `buf_add` naga validation as translated | **fail** | `Constant [1] InitializerExprType`: SPIR-V `WorkgroupSize` spec-constant composite becomes a WGSL `const` built from overrides |
| A | after pinning that constant and the entry point to (64,1,1) (`pin_workgroup_size`) | **fail** | `SelectConditionNotABool`: the shader selects between two **arrays** (`select(array<vec4<u32>,2>, …, cond)`, the dispatch-region block); SPIR-V `OpSelect` on composites is valid, WGSL `select` is scalar/vector only |
| A | `RESIDENT_TABLES` vertex stage -> naga | **fail** | `BindingCollision`: two differently typed views (`array<u32>`, `array<vec2<u32>>`) of the same binding |
| A | `RESIDENT_TABLES` fragment stage -> naga | pass | validated |
| B | MSL source -> WGSL | not attempted | naga has no MSL frontend (`front::{wgsl, spv, glsl}`) |

**Verified**: one real metallib function (a fragment shader with no resources) reached WGSL and produced the right
pixels on wgpu. **Not verified**: any vertex or compute shader, any shader with buffers, textures or samplers. No
claim of metallib compatibility follows from this.

## What blocks the general case

From the runs above (`[measured]`) and from metal2vulkan's interface descriptions (`[from the translator]`):

| Metal shader feature | WebGPU / WGSL | status |
|---|---|---|
| buffer access through device addresses (`device T*`, the translator's default) | no pointers into buffers, no `bufferDeviceAddress` | blocks [measured] |
| 64-bit integers (address math, `long`) | no i64 in WGSL | blocks [measured: required with BDA] |
| argument buffers / resident resource tables (set-1 descriptor arrays) | `binding_array` only as a native wgpu feature | partial [from the translator] |
| push constants (dispatch region, slot bind offsets) | `var<immediate>`: wgpu `IMMEDIATES` feature, not core WebGPU | native only [from the translator] |
| `OpSelect` / `select` on arrays and structs | scalar/vector only | needs an IR rewrite [measured] |
| aliased views of one binding with different element types | one variable per binding | needs a rewrite [measured] |
| threadgroup size as specialization constants | overrides ok, but `WorkgroupSize` composite is not | rewritten here [measured] |
| `[[point_size]]` output | not in WGSL | drop or emulate [observed by the earlier run] |
| tessellation, mesh, tile/imageblock shaders, raster order groups, function pointers/visible functions, ray tracing | not in WebGPU | unsupported (WebGPU has none of them) |
| `half` | `f16` extension | optional feature |
| simdgroup functions | subgroups extension, partial | partial |

## Direction

Feeding metal2vulkan's Vulkan-shaped SPIR-V to naga works only for resource-free stages. A WebGPU target needs the
translator itself to lower for a WebGPU profile: buffers as bound storage arrays with offsets (as `RESIDENT_TABLES`
already does), no composite selects, one typed view per binding (or `array<u32>` + bitcasts), push data in a uniform
buffer for browsers, and a WGSL (or naga IR) backend after its own canonicalization. That is translator work, not
glue: estimated, not measured.

`src/air.rs` (metallib -> SPIR-V with a chosen device profile), `src/xlate.rs` (naga), `src/gpu.rs` (wgpu execution),
`src/reference.rs` (expected behaviour), `src/bin/report.rs` (the matrix).
