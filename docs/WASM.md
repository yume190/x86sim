# arm64 Mach-O to WebAssembly: investigation, prototype and feasibility

Can the arm64 code of an iOS-simulator process run as WebAssembly (WASM), eventually in a browser, and can its Metal
rendering reach WebGPU? This document records what x86Sim's code actually does (verified against source), the
prototype built to test the idea, measured results, and the answer. Everything marked **[measured]** was run on
2026-11-27 on an Apple M3 Max (macOS 27.2); **[inference]** marks reasoning not backed by a run.

Prototype pieces (all under `tools/`, each self-contained, nothing in the product changed):

| piece | what |
|---|---|
| `tools/a64wasm` | arm64 Mach-O -> WASM translator (dynarmic's A64 decoder + IR, a new IR -> WASM backend), x86Sim's A64 interpreter as a WASM module, tests, benchmark |
| `tools/a64run` | runner: wasmtime + WASI + the `a64.hostcall` import into mtlgpu; an arm64 guest that draws through it |
| `tools/mtlgpu` | Metal-like API over wgpu with an opaque-handle host-call ABI ([README](../tools/mtlgpu/README.md)) |
| `tools/mtlshader` | shader experiment: real metallib -> metal2vulkan -> SPIR-V -> naga -> WGSL -> wgpu ([README](../tools/mtlshader/README.md)) |
| `tools/a64sim` | runs iOS-simulator programs linked with libSystem through WASM: Apple's own dyld_sim and dyld shared cache in a 64 GB memory64, translated while they run, libsystem_kernel/platform/pthread on the host (section 6) |
| `tools/a64web` | a64sim in a browser tab: the translator compiled to wasm32, the host ported to JS in a Web Worker, a 16 GB memory64; hello and the 4000 neonfp cases match arm64 hardware in Chromium 150 [measured] ([README](../tools/a64web/README.md)) |

## 1. How x86Sim runs arm64 code today

### Loading and execution

1. Darling's `mldr` sees an arm64-only Mach-O (`runs_as_arm64()` / `mldr_runs_as_arm64()`, darling fork
   `src/startup/mldr/mldr.c` ~262, `fat_slice.c:163`) and re-executes itself on `arm64host` with `X86SIM_A64_EXE` and
   `DYLD_*` renamed to `X86SIM_A64_DYLD_*` (`arm64_reexec()`, `mldr.c:285`).
2. `host/arm64host/arm64host.c` (an x86_64 Darwin program) loads the ELF `libarm64jit.so` through Darling's elfcalls
   and calls `a64_host_main` (`arm64host.c:37`).
3. `a64_host_main` (`linux/arm64jit/host.cpp:1503`) builds stub dylibs for `libsystem_kernel/platform/pthread`,
   reserves `0x1C0000000-0x300000000` for the dyld shared cache (`:1624`), maps the commpage (`map_commpage`, `:160`),
   maps the executable and the runtime's `dyld_sim` (`map_macho`, `:85`: segments `mmap`ed at their link or placement
   address), patches dyld_sim (`dyld_sim_patches`, `dyldsim.cpp`), then runs dyld_sim's entry and the program's main
   through `GuestThread::call` (`:1666-1672`). dyld_sim (Apple's, arm64) maps the shared cache and binds everything.
4. `GuestThread` (`linux/arm64jit/a64.h:46`, `jit.cpp:884`) holds one dynarmic `A64::Jit` per native thread, an
   8 MB guest stack and the guest TSD; translated code is shared by the process's threads (`shared_code`,
   `jit.cpp:810`). `call()` (`jit.cpp:1003`) runs `Jit::Run` until the guest returns to the exit stub; native code
   can re-enter guest code (nested `Run`).

### Translation pipeline (dynarmic, x86sim fork at `9411b75d`)

```mermaid
flowchart LR
    W[A64 word] --> D[Decode<br/>frontend/A64/decoder/a64.inc]
    D --> T[TranslatorVisitor<br/>frontend/A64/translate/impl/*.cpp]
    T --> IR[IR::Block + Terminal<br/>ir/opcodes.inc, ir/terminal.h]
    IR --> P[passes<br/>ir/opt/*]
    P --> X[x64 emitter + reg alloc<br/>backend/x64/*]
    X --> C[x86-64 code cache, AOT image]
```

- `A64::Translate(LocationDescriptor, MemoryReadCodeFuncType, TranslationOptions)`
  (`frontend/A64/translate/a64_translate.cpp`) decodes until a block ends and returns an `IR::Block`; undecodable
  instructions become an `Interpret` terminal.
- The IR (`ir/opcodes.inc`) has 730 opcodes: 62 A64-specific, ~430 SIMD/FP (shared with A32). Flags are lazy
  pseudo-ops (`GetNZCVFromOp`, `GetCarryFromOp`, ...). Memory is `A64ReadMemory*/WriteMemory*`, `Exclusive*`, and the
  fork's LSE `AtomicRMW/AtomicCAS`. Terminals: `LinkBlock`, `LinkBlockFast`, `PopRSBHint`, `FastDispatchHint`,
  `ReturnToDispatch`, `Interpret`, `If`, `CheckBit`, `CheckHalt`.
- Passes (`ir/opt/passes.h`; order in `backend/x64/a64_interface.cpp:785-805`): Polyfill, CallbackConfig, Naming,
  GetSetElimination + DCE, ConstantPropagation + DCE, MergeInterpretBlocks, StubLink (x86Sim), IdentityRemoval.
- **`ir/`, `frontend/` and `interface/` include nothing from `backend/`**: the IR is backend-independent. The
  backend-specific parts are the emitters (`EmitA64*` per opcode), register allocator, block cache/dispatcher, RSB,
  fastmem, and the JIT state layout (`backend/x64/a64_jitstate.h`: NZCV kept in **x86 EFLAGS layout**,
  `nzcv_util.h`). The arm64 backend has A64 support; riscv64's A64 emitters are all `UNIMPLEMENTED()`. There is no
  IR interpreter.
- The fork's cold-block interpreter (`backend/x64/a64_interp.cpp`, `InterpretBlock` at :612) interprets **A64
  machine code directly**, not IR: branches, integer data processing, loads/stores, barriers; it stops before SIMD/FP
  arithmetic, SVC, system registers, exclusives and atomics. Despite living in `backend/x64`, it only depends on
  `A64JitState` and `UserCallbacks` and is portable C++ (built here for arm64 and wasm32 unchanged).

### Runtime services around translated code

- **One address space.** `fastmem_pointer = 0` (`jit.cpp:904`): guest address == host address (`a64.h:5`). Memory
  callbacks dereference guest pointers directly after dropping the top byte (`GuestThread::rd/wr`, `a64.h:121`).
- **The svc boundary** (`boundary.cpp`). The cache's `libsystem_kernel/platform/pthread` are replaced by stub dylibs
  whose exports are `svc #i; ret`; `CallSVC` (`jit.cpp:1146`) runs handler `i`, which passes x0-x7/d0-d7 **as is**
  (pointers included) to Darling's native x86 function (`h_generic`, `boundary.cpp:103`; `a64_ncall` in
  `callconv.S`). Native code calls guest functions through generated x86 trampolines (`guest_callable`,
  `boundary.cpp:137`). The runtime itself never executes `svc #0x80`; XNU syscalls and Mach traps are Darling's
  (`libsystem_kernel` in darling-xnu, `darlingserver` for Mach IPC/threads/VM).
- Signals, thread suspension, TSD shared with native code, the `objc_msgSend` inline cache (`objc.cpp`), Swift
  conformance scans (`swiftconf.cpp`, `swiftscan.cpp`) and the AOT image (`jitcache.cpp`) all assume native x86
  code and shared pointers.

### Reuse for a WASM target

| component | verdict | why |
|---|---|---|
| A64 decoder + translator + IR + generic passes | **reuse as is** | backend-free; compiled here without any backend (boost/fmt/mcl headers only) |
| cold-block interpreter `a64_interp.cpp` | **reuse as is** | portable; built for wasm32-wasi unchanged |
| x64 backend, reg alloc, block linking, RSB, fastmem, AOT image | **replace** | x86 machine code; WASM needs structured control flow, no patching, no code pointers |
| `A64JitState` / NZCV x86 layout | **replace** | a WASM state block with NZCV in A64 layout |
| `libarm64jit` (svc boundary, trampolines, signals, TSD, objc/swift shortcuts) | **redesign** | all of it passes guest pointers to native code in the same address space |
| Darling (mldr, libsystem_kernel, darlingserver) | **not portable** | a Linux process model: threads, futex, memfd, signals, `MAP_FIXED`, Unix sockets |
| metalhostd/vkmtl object model, VKMTL command list | **reuse the shape** | Metal-shaped command stream; its transport (socket + memfd) and `gpuAddress` replies are not |
| metal2vulkan AIR translator | **partially** | output is Vulkan SPIR-V relying on device addresses and int64 (section 5) |

## 2. Design: ARM64 to WASM

```mermaid
flowchart TD
    M[arm64 Mach-O] --> L[Mach-O reader: segments, chained-fixup rebases, LC_MAIN / LC_UNIXTHREAD]
    L --> B[block discovery: entry, symbols, data pointers into __TEXT, return addresses, ADR constants]
    B --> F[dynarmic A64::Translate per block + backend-free passes]
    F --> E[IR -> WASM backend: one function per block, tail-call linking]
    E --> W[WASM module: guest image as data, pc lookup table, runtime helpers]
    W --> R[runtime: WASI for XNU syscalls, a64.hostcall for GPU, a64interp for misses]
```

**Three architectures compared.**

| | interpreter compiled to WASM | AOT translator | hybrid AOT + interpreter |
|---|---|---|---|
| complexity | lowest (reuse `a64_interp.cpp`) | IR backend + block discovery | both, sharing one state layout |
| speed [measured] | 127x native | 3.2-3.9x native | 4.6x native (all blocks found statically) |
| code it can run | only what the interpreter decodes (no FP/SIMD, no MSR NZCV) | blocks found before run time | AOT blocks + interpreter for misses |
| self-modifying / JIT guests | yes | no | misses only (no new WASM at run time) |
| portability | any WASM engine | needs tail calls (or the dispatcher loop, 6x) | same |

The answer is **hybrid**, with a translator in the runtime later (section 8): static discovery cannot see every
indirect target in large binaries, and generated code (JavaScriptCore) is only known at run time.

**CPU state.** A fixed block in linear memory (`tools/a64wasm/src/abi.h`): x0-x30, sp, pc, NZCV in A64 layout, halt
flag, FPCR/FPSR, TPIDR, v0-v31 (16 bytes each). IR values live in WASM locals (`i32` for U1/U8/U16/U32/NZCV, `i64`,
`v128`); guest registers are loaded/stored per `A64GetX/SetX` (dynarmic's get/set elimination removes most).

**Memory.** One guest window: guest address g (top byte ignored, as Darwin's tagged pointers need) lives at linear
address `g - window_lo + guest_base`. Checked mode compares the offset with the window size per access (a guest
fault is a clean error, not aliasing); unchecked mode relies on WASM's own bounds (faster, aliasing possible).

**Flags and branches.** NZCV is materialized only when the IR asks (`GetNZCVFromOp` on Add/Sub/logic ops); conditions
are computed from the stored word. Blocks are WASM functions; direct successors are `return_call`s, indirect branches
and returns go through a pc -> table-index lookup and `return_call_indirect` (the RSB is not needed: the WASM call
stack does not grow). Without tail calls a dispatcher loop runs every block.

**Atomics and ordering.** Exclusives use a per-module monitor (single guest thread); `DMB/DSB` are no-ops (one
thread). Multiple guest threads need WASM threads (shared memory) with the exclusive pair implemented as
`i64.atomic.rmw.cmpxchg` on the marked address [inference].

**SIMD/FP.** Integer NEON lowers to SIMD128 (shuffles, lane-wise ops, per-lane loops where SIMD128 has no
equivalent; 8/16-bit saturating add/sub, halving and rounding-halving adds, absolute differences, pairwise min/max,
TRN and 16/32-bit saturating narrows with SIMD128's own instructions, FPSR.QC set when a lane saturated). The other
saturating ops (32/64-bit add/sub, SQABS/SQNEG, SUQADD/USQADD, SQDMULH/SQRDMULH/SQDMULL, saturating and rounding
shifts, 64-bit narrows, URECPE/URSQRTE, scalar SQADD...) call `a64.vint`, which computes every lane by the ARM
pseudocode with 128-bit intermediates and reports saturation for QC. Scalar FP add/sub/mul/div/sqrt/min/max/compare/
round/convert use WASM's own f32/f64, which is IEEE 754 with round-to-nearest-even: ARM's arithmetic with FPCR = 0
(Darwin's default), except that WASM may return any quiet
NaN where ARM returns a specific one. Fused multiply-add, reciprocal estimates and steps, FRINTA, half precision and
non-nearest rounding go to a host helper running dynarmic's own ARM soft-float code (`common/fp`, with the guest's
FPCR; FPSR flags accumulate). AES rounds, PMULL and CRC32 use dynarmic's `common/crypto` through helpers; SHA-256 is
rewritten into vector IR by dynarmic's polyfill pass. The helpers exist in the runtime-translation mode (a64sim);
the AOT tool refuses blocks that need them. Vector FP (`FPVector*`) follows the same split: f32x4/f64x2 add, sub,
mul, div, sqrt, min/max (and the NaN-ignoring FMINNM/FMAXNM, FMULX's 0 x inf = 2 by selects), compares, FADDP by
shuffles, rounding and fixed-point conversions in the four IEEE modes; abs/neg are sign-bit operations at every
width; FMLA/FMLS, estimates and steps, FRINTA/FRINTX, half precision and other rounding modes call `a64.fpv`
(the soft-float on every lane). [measured: section 6]

**Calls into the runtime.** `svc #0x80` is the XNU syscall path (x16 = number); the prototype implements exit,
read, write and getpid over WASI. `svc #0x100` is the GPU host interface (`a64.hostcall`, function in x16, args
x0-x7, result in x0). Unsupported svc numbers stop the run with a message.

**Fallback.** Blocks with an unsupported IR opcode get a stub that saves the pc and calls the interpreter module
(hybrid) or stops with `unsupported IR in the block at pc ...` (AOT, exit 122). Misses (no block at a pc) go to the
interpreter (hybrid) or stop (AOT, exit 121). Nothing silently continues.

**Dynamic linking.** The AOT tool refuses binaries with binds (`dynamic linking is not implemented`) and applies
chained-fixup rebases for a load at the link address. a64sim runs Apple's dyld_sim instead (section 6).

## 3. The prototype

### Build and run (Linux or macOS)

```sh
git submodule update --init external/dynarmic
(cd external/dynarmic && git submodule update --init externals/mcl externals/fmt)
cmake -S tools/a64wasm -B out/a64wasm -G Ninja [-DBOOST_INCLUDE=<dir with boost/variant.hpp>]   # libboost-dev on Linux
ninja -C out/a64wasm                                   # a64wasm (translator), a64interp (native interpreter baseline)
tools/a64wasm/interp/build-wasm.sh <wasi-sdk> external/dynarmic out/a64wasm/a64interp.wasm
tools/a64wasm/tests/build-samples.sh out/samples       # clang + ld64.lld, no Apple SDK
out/a64wasm/a64wasm out/samples/hello.macos -o hello.wasm [--mode aot|hybrid|interp] [--unchecked] [--no-tailcall]
wasmtime run -W tail-call=y,exceptions=y hello.wasm    # hybrid/interp: --preload a64interp=out/a64wasm/a64interp.wasm
WASMTIME=wasmtime tools/a64wasm/tests/run-tests.sh out/a64wasm out/samples
tools/a64wasm/tests/bench.sh out/a64wasm out/samples
cargo build --release --manifest-path tools/a64run/Cargo.toml
tools/a64run/test.sh out/a64wasm out/samples [--window]
```

Toolchain used: clang 23 / Apple clang, ld64.lld, CMake + Ninja, wasi-sdk 34, wasmtime 51, wasm-tools 1.263, boost
1.86 headers, cargo 1.98. Run here on macOS only; the Linux build is the same commands [not run on Linux].

### Inputs

The samples are freestanding arm64 Mach-Os (no libSystem: `tests/samples/rt.h` makes XNU syscalls with
`svc #0x80`), so the same binary runs natively on an arm64 Mac (the reference) and through a64wasm:
`hello` (also built for the iOS-simulator platform), `calls` (recursion, function-pointer table rebased by chained
fixups, jump table, 64-bit division edge cases), `insn` (1500 generated instruction cases, fixed seed:
`tests/insn/gen-insn.py`: add/sub with shifts and extends and carries, logic with immediates, shifts, multiply-high,
divide, conditional select/compare, bitfield, extract, clz/rbit/rev, move-wide, conditional branches, loads/stores
of every width with sign extension, pre/post-index, pairs; each case's x0 and NZCV are printed), `bench` (integer
kernels), `fp` (must be refused) and `dylib_import` (must be refused).

### Tests [measured]

`tests/run-tests.sh` runs each sample through the native interpreter and six WASM modes (AOT checked, unchecked, no
tail calls, hybrid, hybrid with every third block forced into the interpreter, interpreter only) and compares stdout
and exit status with `tests/expected/*`, recorded by running the binaries natively on arm64 hardware (on an arm64 Mac
it also re-checks the recording): **38 passed, 0 failed, 3 skipped** (the interpreter has no `MSR/MRS NZCV`, which
every `insn` case uses). All 1500 instruction cases match hardware in all AOT modes and hybrid.

`tools/a64run/test.sh`: the GPU guest (section 5) offscreen in AOT and hybrid mode, pixels checked, and 120 frames in
a window: all pass.

### Output size and translation time [measured]

| sample | guest instructions | blocks | translate (ms) | module (bytes) |
|---|---|---|---|---|
| hello | 20 | 5 | 57.3 | 3,909 |
| calls | 669 | 120 | 58.2 | 35,271 |
| bench | 697 | 104 | 57.4 | 39,376 |
| insn | 23,284 | 151 | 72.6 | 2,290,350 |
| triangle (GPU guest) | 963 | 145 | 58.3 | 42,464 |

About 57 ms is a fixed cost, most likely the decoder tables being built [inference]; beyond that, ~0.65 us per guest
instruction (insn). Code grows ~24x over arm64 for flag-heavy code (insn) and ~14x for compiled C (bench), before
wasmtime's own compilation (30-40 ms for these modules).

## 4. Benchmark [measured]

`tests/bench.sh`, `bench.c` with 20 rounds of fib(27), a 2 MB sieve, bitwise CRC-32 of 256 KB, 96x96 integer matrix
multiply and quicksort of 100,000 words; every run's output checked against the native one. Best of 3; WASM run time
on modules precompiled by `wasmtime compile`.

| path | run (s) | vs native | peak RSS (MB) | translate (ms) | module (bytes) | wasmtime compile (s) |
|---|---|---|---|---|---|---|
| native arm64 (M3 Max) | 0.206 | 1.0 | 4.2 | - | - | - |
| x86Sim A64 interpreter, native | 14.50 | 70.4 | 15.0 | - | - | - |
| x86Sim A64 interpreter in WASM | 26.10 | 126.7 | 12.5 | 58.8 | 8,318 + 17,880 | 0.031 |
| AOT arm64 -> WASM, bounds-checked | 0.803 | 3.9 | 12.4 | 59.3 | 39,376 | 0.037 |
| AOT arm64 -> WASM, unchecked | 0.668 | 3.2 | 12.4 | 60.3 | 36,293 | 0.035 |
| AOT, no block linking (dispatcher) | 1.228 | 6.0 | 12.4 | 57.6 | 40,653 | 0.035 |
| hybrid (AOT + interpreter module) | 0.947 | 4.6 | 12.6 | 57.3 | 41,467 | 0.032 |

Not measured: dynarmic's x86-64 JIT (x86Sim's production path) needs an x86-64 Linux host; it was not run, so there is
no direct number for "existing emulation" except its interpreter tier. Hybrid is slower than AOT although no block
falls back here: its memory is imported from the interpreter module and starts 16 MB higher; the cause was not
investigated.

## 5. GPU: Metal-like API on WebGPU

`tools/mtlgpu` implements the Metal-shaped subset needed for a triangle on wgpu with opaque handles, explicit
releases and a host-call ABI; `tools/a64run` connects it to translated guests. **Verified end to end [measured]**: an
arm64 Mach-O (`tools/a64run/guest/triangle.c`) makes 69 host calls through `svc #0x100` while running as WASM in
wasmtime (device, queue, vertex buffer, WGSL library, pipeline, 3 frames of nextDrawable -> render pass -> present ->
commit -> wait), reads two pixels back (the red triangle, the clear color), and releases everything; the runner
writes the frame as a PNG. The same module presents 120 frames to a macOS window. Details, ABI, compatibility
matrix and GPU measurements: [tools/mtlgpu/README.md](../tools/mtlgpu/README.md).

How it relates to x86Sim's Metal path: guest Metal calls reach Apple's `MTLSimImplementation` inside `metalhostd`,
whose device is our `VKMTLDevice` (`host/metalhostd/vkmtl.m`) sending the VKMTL protocol (22 requests, 46
command-buffer commands) with memfds to `linux/mtlvk` (Vulkan through metal2vulkan). For WASM, `VKMTLDevice`'s
messages would become `a64.hostcall`s to an mtlgpu that implements the VKMTL command list; the memfd zero-copy path
has no WebGPU equivalent (uploads become copies) and `BUF_NEW`'s `gpuAddress` reply must go [inference: not built].

Shaders: guests ship AIR in metallibs. The experiment ([tools/mtlshader/README.md](../tools/mtlshader/README.md))
ran a real Apple-compiled fragment shader through metal2vulkan -> naga -> WGSL on wgpu with pixel-exact results, but
every shader that touches a buffer failed: metal2vulkan's SPIR-V uses device addresses and int64 (WGSL has neither),
and its no-device-address mode emits composite selects and aliased bindings that WGSL rejects.

## 6. Apple's dyld_sim and libSystem in WASM (a64sim)

`tools/a64sim` (Rust, wasmtime) runs an ordinary iOS-simulator executable linked with libSystem. It does what x86Sim's
`a64_host_main` does (`linux/arm64jit/host.cpp:1503`), with WASM in place of dynarmic's x86 backend:

```mermaid
flowchart TD
    E[iOS-simulator executable + runtime's dyld_sim] -->|mapped at their addresses| M[one 64 GB memory64: guest address = linear address]
    C[dyld shared cache, 3.7 GB] -->|host mmap into the memory, pages on touch| M
    M --> D[dispatcher: pc not translated yet?]
    D -->|translate a batch of up to 256 blocks: dynarmic frontend + IR -> WASM| W[one WASM module per batch, sharing memory and the block table]
    W -->|branch to a known block: tail call; unknown pc: pc hash table, else back to the dispatcher| D
    W -->|svc #i of a stub dylib export| H[host: libsystem_kernel / platform / pthread, dyld_sim's SyscallHelpers]
    W -->|FMADD, FRECPE, SQDMULH, AES, PMULL, CRC32...| F[host helpers: dynarmic common/fp, common/crypto, ARM pseudocode]
```

- **Memory.** wasmtime gives one memory64 of 64 GB (address-space reservation, pages on use). Guest address g (top
  byte ignored) is linear address g, checked against `[4 GB, 64 GB)`. The executable and dyld_sim are mapped with the
  host's `mmap(MAP_FIXED)` over the memory's own pages, as dyld_sim's own mmaps of the shared cache are: nothing is
  copied. The 5 GB fixed cache window of x86Sim fits as is.
- **Translation while running.** The C API `tools/a64wasm/include/a64wasm_dyn.h` translates a batch from a missing
  pc into a module importing `env.memory`, `env.table` and the helpers; the host enters each block into a pc hash
  table in guest-invisible memory that translated code probes for indirect branches and returns. This table has
  2^20 slots and stops accepting new keys at 3/4 occupancy; later blocks remain in the host's `known` map and a
  guest lookup miss returns to the dispatcher. Filling the table previously made SpringBoard's host thread spin
  forever inserting a new key; a native sample identified that probe loop.
- **The host's three libraries.** As on a Mac (and in x86Sim), the cache only has placeholders for
  libsystem_kernel, libsystem_platform and libsystem_pthread. a64sim generates stub dylibs from the placeholders'
  export tries: 1839 functions become `svc #i; ret` (implemented in `tools/a64sim/src/sys.rs`), data exports get
  arm64 values. dyld_sim's 70 SyscallHelpers are host functions too.

**Results [measured, iOS 27.2 runtime 24B8117 on the Mac's installed simulator runtime, read in place]:**

| | native arm64 (`DYLD_ROOT_PATH`) | a64sim |
|---|---|---|
| `printf("hello from libSystem, argc=%d\n")`, `return 3` | `hello from libSystem, argc=3`, status 3 | identical |
| 4000 generated NEON / FP cases (`tests/gen-neonfp.py`), incl. FPSR.QC | recorded | all 4000 identical |
| wall time of hello (best of 3): both caches warm | 0.00-0.01 s | 0.16 s |
| wall time of hello: empty caches (translates, compiles, stores) / caches off | - | 1.76 s / 1.48 s |
| peak RSS (caches warm / compiling) | - | 103 / 145 MiB |
| translated | - | 624 modules, 23,648 blocks, 111,240 guest instructions, 7.1 MB of WASM |
| where the time goes, caches off | - | translation 176 ms; wasmtime compilation 1,214 ms |
| where the time goes, caches warm | - | validating and loading 624 translations 18 ms; loading 624 compiled modules 83 ms |
| neonfp (4000 cases in one 157,000-instruction function): caches warm / empty / off | - | 0.19 s / 8.80 s / 8.53 s |

**Caches.** In `$A64SIM_CACHE_DIR` (default `~/.cache/a64sim`; `A64SIM_CACHE=0` turns them off):

- `translations/` (`tools/a64sim/src/xcache.rs`): a batch's wasm depends only on the instruction words the
  translator read, the batch settings and the translator build. The module has no table position in it (it imports
  its offset as `env.table_base`) and no other batch's table index (branches out of the batch go through the pc
  hash table), and a batch is the part of its function reachable from its pc, not followed into callees. a64sim
  records the words with the result; any process or later run needing the batch at that pc re-reads them and reuses
  the module when all agree. Changed guest code misses (measured: hello rebuilt with another string and exit status
  re-translated 1 of 624 batches and printed the new text). The directory is per translator build (an FNV hash of the
  static libraries `build.rs` links), with separate batch, checked-access and fusion settings below it. Stale build
  directories are renamed aside and removed on a background thread. hello: 10 MB.
- compiled modules, beside the translations: a translation records its wasm's SHA-256 when it is saved, and the
  module Cranelift compiled from it is serialized under that digest (`<digest>.cmod`). A disk hit mmaps it
  (`Module::deserialize_file`: no hashing, no decompression; a different wasmtime or engine setting recompiles and
  replaces it). `A64SIM_MODULE_CACHE=0` turns this store off. Within one a64sim, a batch's compiled module is shared
  by every process that reaches it, and a pc whose batch is already translated skips the interpreter tier. This
  replaced wasmtime's `Config::cache`, which hashed, decompressed and rewrote statistics files on every hit: cgdraw
  warm module loads 296 -> 101 ms, real 3.03 -> 2.78 s, at 3x the disk (uncompressed, 190 MB).

**Warm boot [measured, standard 33 jobs, cache from an earlier boot of the same build].** Home screen at 131 s
(cold, empty cache: 178 s; before this work ~6.5 min). Of the 29 processes' 462 s CPU, executing guest code is 424 s
and loading cached code 43 s: every one of 149,268 batches came from the cache.

Execution work since then [measured, warm, interleaved A/B runs on an otherwise idle M3 Max]: reusing a window check
for the same address within a block (read-modify-write 4.18 -> 3.15 ns, native 0.68), inline pc-hash probes at
cross-batch transfers, small leaf callees emitted inside their callers' batches (direct call + return 6.0 -> 3.3 ns),
and os_unfair_lock fast paths as guest CAS stubs with the host only on contention (lock + unlock 289 -> 20 ns, native
2). Home moved 130.5 -> 123.5 s (median of two runs each), far less than the microbenchmarks: SpringBoard is the
critical path and is CPU-bound on one host thread (113-116 s of CPU by home, 2 s blocked), since every guest thread
of a process runs on that process's single host thread. The objc method cache behaves exactly as natively
(cold misses, growth, then none); method-list search stays ~25x native.

Warm boots also exposed a host-descriptor bug: compiled modules stay mapped with their files open, so host fds
passed 1024, and `select` refused any guest fd whose host fd was above FD_SETSIZE. Foundation's stream polling then
retried forever and SpringBoard never idled after home (25.7M -> 145.8M select calls in 60 s). Host fd sets are now
sized to the highest host fd (`select$DARWIN_EXTSN`), with `tests/selectfds` covering it: SpringBoard's execute time
to 60 s after home 163 -> 100.5 s, all-process CPU 497 -> 431 s.

**Where SpringBoard's time goes [measured, warm].** `A64SIM_PERFMAP=1` writes each batch's code range to
`/tmp/perf-<host pid>.map` (all guest processes share one host process; each runs on a host thread named
`pid <task>`), so macOS `sample` attributes JIT time to guest functions; `A64SIM_GUEST_SAMPLE=<ms>` samples the
running guest thread's lr and frame-pointer chain to `/tmp/a64sim-gsample-<task>.txt`, which host stacks cannot show
(batches return to the dispatcher). Two thirds of SpringBoard's host-thread samples before home are in dyld_sim
(`mach_o::Header::forEachLoadCommand`, `forEachSegment`, `Image::makeFromDyldMapped`, `validLinkedit`): its launch,
before `main`, takes 56 s of the 114 s to home (InputUI 25 s, assistantd 14 s, most processes ~2.5 s). SpringBoard
depends on ~1,430 images, many of them frameworks outside the shared cache (SpringBoard.framework alone is 36 MB),
which dyld maps, fixes up and binds at every launch; dyld_sim keeps no launch closure. Loading and binding
SpringBoard.framework's closure up to the first add-image notification: native 4.15 s, a64sim 51.3 s (12.4x, the
ordinary translation cost, not a pathology). Faster execution shrinks it in proportion; skipping it needs the
post-launch state saved and restored.

**Dyld launch snapshots [measured, warm, standard 33 jobs] (`tools/a64sim/src/dsnap.rs`).** At dyld_sim's
`notifyMonitorOfDyldBeforeInitializers` helper every image is mapped, fixed up and bound and no initializer has run:
the process is one thread with no open descriptors and no Mach names beyond those every task starts with, so its
state is guest memory plus the CpuState. a64sim saves it there (the VM map, each range's host backing: a private
file mapping at an offset or anonymous memory, and the pages that differ from that backing; SpringBoard: 10 MB) under
a SHA-256 of the launch's inputs (a64sim's and the executable's size/mtime/inode, dyld_sim, the stub dylibs, argv,
environment, apple strings) and checks every mapped file's size/mtime/inode on load. The next launch with that key
maps it back and resumes dyld where the helper returns; initializers and `main` run as usual. Three variables change
at every boot or launch but are not read by dyld (`SIMULATOR_BOOT_TIME`, `XPC_SIMULATOR_HOLDING_TANK_HACK`, an app's
`XPC_SERVICE_NAME`): the key takes only their page count, and the restored process gets this launch's strings written
over the saved ones. Two pitfalls: `proc_regionfilename` reports the next file-backed entry for anonymous memory
(PROC_PIDREGIONPATHINFO with the entry's own address is used), and the host's offset of a written copy-on-write
entry is its private copy's, not the file's (the guest region's offset is used). `A64SIM_DYLD_SNAPSHOT=0` turns it
off; the directory is capped at `A64SIM_DYLD_SNAPSHOT_MB` (default 2048) least recently used first.

| warm boot, same cache | home | SpringBoard dyld launch |
|---|---|---|
| recording snapshots (56) | 124.5 s | 56.6 s |
| restoring | 62.3 s | 1.3 s |
| restoring, again | 58.3 s | 1.3 s |

The restored boot's home screen matches the unsnapshotted one. Each boot still records two new snapshots: app
`xpcproxy_sim` launches carry the instance tag in argv (~0.5 s each). The suite passes with every program restored
from a snapshot.

**Compile cost [measured, Apple M3 Max, 2026-12-01].** Compiling is what makes a64sim slow, not running the code: a
cold SpringBoard boot spent 215 s of its 253 s CPU in Cranelift (76,095 batches). On the same 78,744 blocks of real
batches, dynarmic's own backend (x86Sim's path; arm64 backend here) takes ~8 us a block, a64wasm's translation to
wasm ~5 us, Cranelift ~160-200 us plus a fixed cost per module (`tools/a64sim/target/work/compilebench`). What
lowers it:

| cgdraw (one process, fresh cache dir) | cold | warm (cache) |
|---|---|---|
| before (batch wasm held its table base and other batches' indices) | 15.5 s, 3,859 batches | 4.1 s (3,681 of 3,855 batches hit) |
| position-independent batches | 20.7 s, 7,236 batches | 4.4 s (all hit) |
| + pure helpers in one runtime module (`rt`) | 16.9 s | 3.5 s |
| + each batch imports only the functions and signatures it uses (fixed cost 843 -> 521 us a module) | 18.1 s* | 3.6 s |
| + cold blocks run in x86Sim's interpreter up to 128 times first (`A64SIM_INTERP`, 0 off) | 9.1 s, 2,490 batches | 2.8 s |

\* measured while a device boot ran beside it (CPU 71 -> 66 s against the row above under the same load). Cranelift
`OptLevel::None` with single-pass register allocation compiled 36% faster but ran the warm case twice as slowly:
the defaults stay. The interpreter (dynarmic fork `backend/x64/a64_interp.cpp`, linked natively through
`tools/a64wasm/interp/sim_glue.cpp`) takes integer code, loads/stores and branches; svc, exclusives, atomics, FP
arithmetic and system registers stop it and the block is translated from there. Its threshold is higher than
x86Sim's 2 because a compiled block costs ~25x more here (N 0/8/32/64/128: cold 17.7/12.8/10.0/9.7/9.1 s). The
browser build uses the same position-independent batches and `rt` module, but not the native interpreter.

The neonfp cases cover integer NEON (add/sub/mul, compares, min/max, abs, logic, cnt, rbit, dup, shifts by
immediate and by register, zip/uzp/trn, ext, uxtl/sxtl, xtn, saddlp/uaddlp, smull/umull, clz, tbl/tbx, rev16/32/64,
addp, addv, smaxv/uminv/saddlv/uaddlv, ins, umov, movi, cmhs/cmhi), saturating and halving integer NEON with FPSR
read back (sqadd/uqadd/sqsub/uqsub vector and scalar, shadd/uhadd/shsub/uhsub/srhadd/urhadd, sabd/uabd/saba/uaba and
the long forms, smaxp/sminp/umaxp/uminp, sqxtn/sqxtun/uqxtn(2) vector and scalar, sqshrn/uqshrn/sqrshrn/uqrshrn/
sqshrun/sqrshrun/rshrn/shrn, sqabs/sqneg/suqadd/usqadd, sqdmulh/sqrdmulh incl. by element and scalar,
sqdmull(2), sqshl/uqshl/srshl/urshl by register, sqshl/uqshl/sqshlu/srshr/urshr/srsra/ursra by immediate,
urecpe/ursqrte; 186 cases end with QC set), CASP and DC CVAU/CIVAC/CVAC, AES/SHA-256/PMULL/CRC32, scalar FP
(arithmetic, fminnm/fmaxnm, fmulx, fused multiply-add, fcmp, all frint forms, single/double/half conversions,
fcvt*/scvtf/ucvtf with fixed-point bits and saturation, frecpe/frsqrte/frecps/frsqrts/frecpx) and vector FP on
.2s/.4s/.2d (fadd/fsub/fmul/fdiv/fmin/fmax, by element, fsqrt, fminnm/fmaxnm, fmulx, fabs/fneg,
fcmeq/fcmgt/fcmge/facge/facgt and the compares with zero, fmla/fmls, frecpe/frsqrte/frecps/frsqrts, all frint
forms, fcvt*/scvtf/ucvtf with fixed-point bits, fcvtl/fcvtn(2) between half, single and double,
faddp/fmaxp/fminnmp/fmaxv/fminnmv) and half-precision lanes (.4h/.8h fabs, fneg, fcmeq, fmla). Inputs that would
make WASM-native FP produce a NaN are left out (payloads may differ); soft-float operations get NaNs too.

**Opcode coverage [measured].** `a64opcover` (`tools/a64wasm/tests/opcover.cpp`) translates 48 random encodings of
each of the 639 A64 patterns in dynarmic's decoder through the dynamic API: **0 IR opcodes are left unlowered**.
CASP is a compare and conditional store (one guest thread); DC cache maintenance is a no-op (linear memory has no
caches), DC ZVA raises the guest exception, as DCZID reports it prohibited; SM4's S-box is a helper (not run on
hardware: Apple CPUs lack FEAT_SM4). What dynarmic's decoder itself does not have (its commented `INST` lines) is
out of every backend's reach, x86Sim's x64 included: SQDMLAL/SQDMLSL, SQRDMLAH/SQRDMLSH, SQRSHL/UQRSHL, the scalar
SQRSHRN/UQRSHRN/SQRSHRUN, FJCVTZS (JavaScriptCore's double -> int32), FRINT32/64, half-precision vector arithmetic
(FADD .8h ...), BF16, I8MM (SMMLA, USDOT), MTE and pointer authentication (arm64e).

**What libSystem start-up needs from the kernel layer [measured, `--trace` of hello]:** 2,778 host calls to 23
dyld_sim helpers (open, pread, mmap, fcntl, stat, vm_allocate/deallocate/protect, sysctlbyname, ...) and about 75
libsystem functions: string and memory functions, os_unfair_lock (incl. recursive), pthread keys / once / mutexes,
`_os_once`, `_os_alloc_once`, `mach_vm_map`, `mach_port_construct`, `semaphore_create`, `host_get_clock_service`,
`task_set_special_port`, `mach_boottime_usec`, `__commpage_gettimeofday`, `getentropy`, `__sysctl`, `csops`,
`ioctl`, `fstat`, `write`, `__exit`. **No `mach_msg` and no raw `svc #0x80`**: a process that prints and exits needs
no Mach IPC. Two functions are called but not implemented (logged, return 0): `pthread_cpu_number_np`,
`pthread_install_workgroup_functions_np`.

Three things the Mac's libraries rely on that a stand-in must reproduce exactly (each stopped the run until fixed):
dyld_sim checks code signatures of the dylibs it loads (`F_ADDFILESIGS_RETURN` / `F_CHECK_LV`: answered as valid,
as under Darling); dyld_sim's inlined `os_unfair_lock_assert_owner` reads the owner's thread port from the lock
word, so the lock must store it; `exit` flushes stdio under `pthread_mutex_trylock`, whose success value is 0.

**Real simulator binaries [measured, 2026-11-27].** a64sim runs each process as part of a device (`--device <dir>`,
default `~/.local/share/a64sim/device`): `<dir>/data` is its home and the environment is CoreSimulator's (x86Sim's
`mksimdevice.py` set, as an iPhone 17), the apple[] strings include `executable_boothash`, and
`task_get_special_port` hands out a bootstrap port name (nothing answers on it yet). What each runtime program needed
in turn, from Apple's own abort messages:

| program | stopped at | then |
|---|---|---|
| all | `LIBFEATUREFLAGS: No SIMULATOR_ROOT`, `No SIMULATOR_SHARED_RESOURCES_DIRECTORY` | device environment |
| all (libxpc's initializer) | `Kernel bug: Could not obtain task bootstrap port` | bootstrap port name |
| launchd_sim | `LIBMALLOC: couldn't find executable_boothash` | apple[] string |
| `defaults` | runs: CoreFoundation and Foundation start, it prints its usage | - |
| launchd_sim, cfprefsd | `LIBDISPATCH: QoS Maintenance support required`, then `Missing Kevent WORKQ support` | **threads** (below) |
| backboardd, SpringBoard | `LIBDISPATCH: Unable to get the unique pid` | `proc_pidinfo` |
| cfprefsd, backboardd | `Configuration error: failed to fetch our own audit token` (libxpc) | `task_info(TASK_AUDIT_TOKEN)` |
| cfprefsd, backboardd | `API Misuse` in libxpc after their first XPC calls | **Mach IPC**: a bootstrap server (launchd) |
| launchd_sim | aborts writing `(null)/launchd.log` | its bootstrap plist and device layout (x86Sim's `mksimdevice.py`), then posix_spawn of jobs |

**Guest threads [measured].** `tools/a64sim/src/thread.rs`: every guest thread runs on the one host thread; a
translated block entry decrements a budget in the CpuState (`abi.h` `kBudget`, 20,000 blocks per slice) and returns
to the dispatcher at 0; a host call that must wait (a contended mutex or os_unfair_lock, a condition variable, ulock,
a Mach semaphore, a sleep, kevent) sets the pc back to its `svc` and the thread runs it again once woken. libpthread
is ours, so pthread_create/join, mutexes, condition variables, rwlocks and the workqueue are implemented directly;
`kq.rs` implements kqueue/kevent (EVFILT_USER, TIMER, READ/WRITE; others registered silently), the workqueue's kqueue
(kevent worker threads for libdispatch's event manager and root queues) and workloops (thread requests with XNU's
ESTALE condition, one servicer per workloop, NOTE_WL_SYNC_WAIT/WAKE). `tests/threads.c` (4 threads x 100,000 mutex
and os_unfair_lock increments, a condition variable, a dispatch group of 100 blocks on global queues, a serial queue,
dispatch_after + a semaphore) prints the same as arm64 hardware.
`pthread_once`, `os_once`, `os_alloc_once` initializers and TSD destructors run through guest continuations rather
than nested host calls. A callback may block while another guest thread runs; concurrent once callers wait for
initialization to finish. `callbackwait` compares blocking callbacks and four destructor rounds with native output.
Blocking `read` checks descriptor readiness and parks only its guest thread before retrying; nonblocking errors,
zero-length reads and EOF retain the native result. The simhid client previously entered host `libc::read` waiting
for another command and stopped every backboardd guest thread (confirmed by a native sample). `tests/io.c` now
checks delayed pipe/socket writers without a preceding poll/select, as well as the nonblocking/zero-length/EOF paths.



**Mach IPC [measured].** `tools/a64sim/src/mach.rs`, after XNU's osfmk/ipc: ports with receive, send and send-once
rights and dead names, counted as XNU counts them (`ip_srights`: a name holding several user references counts
once); a name space per task; port sets; `mach_msg`, `mach_msg_overwrite` and `mach_msg2` (header in registers,
vector form) with inline data, port, OOL and OOL-ports descriptors and format-0 trailers up to the audit token;
no-senders, send-once and dead-name notifications; MIG and special reply ports; about 20 `mach_port_*` calls; and
EVFILT_MACHPORT receiving straight into the kevent's buffer as `filt_machportprocess` does. Two behaviours had to
follow XNU exactly for libdispatch: an active knote on a workloop issues the workloop's thread request by itself,
and a notification-only MACHPORT event leaves `ext[1]` as registered (libdispatch reads a non-zero one as a received
message: "EVFILT_MACHPORT with no message"). `tests/mach.c` (10 scenarios: replies, timeouts, too-large receives,
descriptors, notifications, port sets, a blocked receive, a MACH_RECV dispatch source, an RPC) prints the same as
hardware.

**Processes [measured].** `proc.rs`, `kernel.rs`: every guest process runs on its own host thread with its own
wasmtime Store, 64 GB memory, guest threads and file descriptor table (guest fd -> host fd); the Mach state and the
process table are shared. A message for a port another process receives on rings that process's doorbell; its
scheduler wakes its receivers and kqueues. posix_spawn (file actions, attributes, special ports,
POSIX_SPAWN_SETEXEC, START_SUSPENDED), wait4, kill and pid_resume are implemented; exit and exec unwind the
process's host thread. A process ends when its last thread does unless it registered a workqueue (a daemon after
`dispatch_main` waits for events, as its parked workqueue threads would). `tests/spawn.c` (a child spawned with a
port of the parent as its bootstrap port sends a message back; waitpid; kill(SIGTERM)) prints the same as hardware.

**launchd_sim and the daemons [measured].** `--simhost` plays CoreSimulator's part (x86Sim's `host/simhost`):
launchd_sim's bootstrap port is a port the host serves, answering MIG 708 with the receive right of the port
launchd_sim serves the device on, then sending MIG 700 ("bootstrap done", as CoreSimulator does) so the system domain
leaves bootstrap mode; the holding-tank child is a process that already ended; `launchd_bootstrap.plist` is written
like `mksimdevice.py`'s with the runtime's job plists named in `A64SIM_JOBS`; the device environment carries
x86Sim's display and input (capabilities plist, `SIMULATOR_FRAMEBUFFER_FRAMEWORK`, `SIMFB_RING`,
`SIMULATOR_HID_SYSTEM_MANAGER`). With x86Sim's MIN + UI_SLIM job list (33 labels) launchd_sim spawns jobs through
xpcproxy_sim (POSIX_SPAWN_SETEXEC) on demand and at load; after 180 s 18 services run, SpringBoard and backboardd
among them. Fixes this needed besides missing calls: reply ports kept in the threads' TSD as libsyscall keeps them
(MIG and libdispatch share the special reply port: TSD slot 8), `pthread_dependency_*` (CoreMotion's run-loop thread
handoff), fileports (XPC's file descriptors), POSIX shared memory and memory entries (macOS POSIX shm objects
accept neither read/write nor MAP_PRIVATE), POSIX named semaphores, `vm_remap` with copy and shared semantics
(libobjc's `imp_implementationWithBlock` trampolines are remapped code pages; without it backboardd jumped into a
zero page), the persona calls answered as the kernel answers a simulator process (no persona: ESRCH / EPERM;
they returned success with nothing filled in), the per-process platform (`PROC_PIDPLATFORMINFO`), code signing as
the kernel reports it (`csops`: status, CodeDirectory identity, team, cdhash; entitlements from
`__TEXT,__entitlements` and the DER blob; the platform classification reads the CMS signer metadata, signatures are
not verified, as the loader never verifies them), `proc_pidpath_audittoken`, Darwin's pointer `fcntl` commands (OFD
locks: SQLite), `pathconf`, an IOKit kernel service (`iokit.rs`: the registry a simulator sees on an Apple-silicon
Mac mini, values measured on a Mac, host-specific ones derived from the device UDID), port and thread lifetimes
(dead ports and finished workqueue threads were never reclaimed: 434k live ports after 300 s, now ~1.4k), and
`mach_msg_destroy` of an unsent message (COPY_SEND / MAKE_SEND own no right). Each has a test in `tests/` compared
with hardware (42 checks). The jobs also get x86Sim's host-configd (the runtime's `configd_sim -b` as the Mac's
SystemConfiguration store, as `mksimdevice.py` does). x86Sim's simshim (`host/simshim/arm64`) goes into the jobs as
in x86Sim (`A64SIM_DEVICE_ENV_DYLD_INSERT_LIBRARIES`) with `X86SIM_NATIVE_CSOPS=1` (no Darling underneath).
Diagnostics: `A64SIM_TRACE=<process,...>` (matching executable/job selectors), `A64SIM_WAITGRAPH=<seconds>`
(blocked threads and queued messages with their owners, plus scheduler snapshots of other live threads including
status, nesting depth, PC/LR/SP and snapshot age), `A64SIM_IPC_COUNTS=SpringBoard,backboardd` (message IDs, counts,
inline bytes and complex-message counts among selected processes), `A64SIM_STDERR=<process,...>` (writes to
stdout/stderr, which launchd points at /dev/null; with `OS_ACTIVITY_DT_MODE`, os_log too), and
`A64SIM_MACH_TRACE=1` (Mach messages only). Diagnostic logging changes timing.

**Boot status [measured, iOS 27.2 24B8117, standard 33 jobs, fresh device].** SpringBoard renders the home screen
with the status bar, app icons, Search and Dock through SimFramebuffer (1206x2622, frame 23). It is still executing
at the 900-second deadline. The RenderBox FP16 error does not recur, and `failed to query region` occurs zero times.
The image is incomplete: the two widgets are white, Calendar's icon is blank, and the wallpaper is black. The known
assistantd null-pointer fault still occurs. This verifies home rendering, not yet launching and leaving an app.

The final VM/FP16 runner passes 76 suite checks, including all 3344 FP16 Native oracle rows (rounding/FZ16/DN,
FPSR/NZCV, and RenderBox encoding `0x2eca2580`). `vmregions` matches all 17 Native rows, covering CoreAnimation's
147456-byte allocation at offset 32; allocator-chosen malloc tags are not fixed, while explicit tags are checked.
The native app launch/Home checks below exposed several issues. The first click test exposed the blocking-read issue
described above. A second issue was simhid's 8-bit `Boolean` constructor parameters where IOKit requires 32-bit
`boolean_t`; the shared declarations and `hidevents` regression fix that ABI mismatch. The suite passes 78 checks
with its Native HID reference running inside an existing Apple simulator. The temporary revised framework was
built for Mac comparison; Linux execution is unavailable here, and the existing Linux shim build path now packages
the shared header. The successful home boot artifacts are in
`tools/a64sim/target/work/renderbox-vm-boot-qnq0ai1q/` (`frame.png`, `command.json`, `result.json`, `stderr.log`).

The next input investigation found a Mach port-set defect: `mach_port_insert_member` removed every previous
membership, behaving like `mach_port_move_member`. CFRunLoop inserts the same wake-up port into each mode's set,
so creating another mode could strand an earlier mode's wake-up messages. Ports now retain multiple memberships;
extract removes only the named membership, destroying one set preserves the others, and move replaces all of them.
The bounded `mach` regression verifies message delivery through both sets, duplicate/missing membership errors,
set destruction and moving/detaching against the Native implementation.

**App launch and Home [measured, native `a64view` window on wasmtime, macOS arm64].** Touches still never reached
SpringBoard: backboardd hit-tested them and called `-[BKHIDClientConnectionManager sendEvent:toClientTaskPort:]`,
whose map is keyed by the task-name port of each HID client, and found no client (logged only at debug level).
`task_name_for_pid` made a new port on every call, so CoreAnimation's context owner and the HID connection named
SpringBoard by different ports. The Home button worked because backboardd routes it by pid. Each task now has one
task-name port (`launchops` checks a repeated lookup; Native and a64sim give `same=1 refs=1`). With that fix,
tapping Settings in the window launches Preferences (image ready 34 s after the tap); its first frame appears about
3 minutes after the tap: title, Apple Account and the setting rows. The Home button then returns to the home screen.
Remaining differences: the row icons stay gray placeholders, and the floating search field is drawn over the last
row without the blur behind it (as the home wallpaper is black). Time is spent compiling: SpringBoard's boot
compiled 76,095 translated batches, 215 s of its 253 s CPU in Cranelift. Evidence:
`tools/a64sim/target/work/native-interaction-b39e2ejl/` (`home-before-tap-window.png`, `app-after-tap-4m-window.png`,
`home-after-app-window.png`).

**App launch and Home with dyld snapshots [measured, 2026-12-02, `a64view --device` with `A64VIEW_TEST_INPUT`, no OS
input events].** FrontBoard gives an app 10 s of wall-clock time to create its scene and 10 s to answer a scene update,
then kills it (0x8BADF00D, "scene-create" / "scene-update watchdog transgression"). Preferences, ~10x slower than
native, hit both: killed before its first frame (a black screen), and again ~16 s after Home once it had drawn. a64sim
now merges FrontBoard's own overrides into SpringBoard's defaults (`com.apple.springboard`) at every boot:
`FBLaunchWatchdogScaleOverride`, `FBLaunchWatchdogFirstPartyScaleOverride`, `FBLaunchWatchdogResumeScaleOverride` and
`DeviceSceneUpdateTimeLimitScale` at 30 (`tools/a64sim/src/main.rs` `device_env`). With them, no watchdog kill in 60 s
after Home:

| warm boot, dyld snapshots restored | run 1 | run 2 |
|---|---|---|
| home screen | 56.1 s | 48.1 s |
| tap Settings -> first change / content drawn | 13.9 / 26.2 s | 15.7 / 28.7 s |
| Home -> back on the home screen | 8.4 s | 7.9 s |

**Single-app service probes [2026-12-02].** `tools/a64sim/demo/singleapp/` contains a normal scene-lifecycle app:
UIKit's label/button counter by default, or a SwiftUI `@main App` / `WindowGroup` counter built with
`SINGLEAPP_LIFECYCLE=swiftui` (bundle ID `com.x86sim.singleapp.swiftui`). The UIKit build also supports a
`UIHostingController` comparison with `--mode swiftui` / `SINGLEAPP_MODE=swiftui`.
Neither lifecycle creates a private scene host or synthesizes button actions.
Both expose `singleapp.counter` and `singleapp.increment` accessibility identifiers. Stderr records monotonic
`uptime_ns` values for main, launch, scene connection/activation, view appearance and actual counter actions.

The build script defaults to `build/linux-swiftc.sh`; `SWIFTC` and `SDK_IOS` may select a comparison toolchain.
The local release comparison builds used Xcode's Swift compiler and iOS 27.2 SDK, `-O`, and ld64.lld; no Linux
execution environment or repository SDKs were available for this probe. On Apple's iOS 27.2 simulator (24B8117),
UIKit and the SwiftUI App lifecycle both displayed their counters. Main-to-`viewDidAppear` was 98.490 ms and
197.795 ms respectively (one run each; lifecycle timestamps, not framebuffer/scan-out measurements).

A direct wasmtime launch with no services reaches main, then UIKit aborts because backboardd is unavailable.
With notifyd, both cfprefsd labels, mobilegestalt, configd_sim, backboardd and the app as a launchd job (plus the
bootstrap's host-configd), UIKit reaches `didFinishLaunching`, but no scene connects within the 120-second probe.
This distinguishes loading UIKit and entering its delegate from creating a visible foreground scene. The runtime's
SpringBoard job hosts `com.apple.frontboard.systemappservices`; backboardd hosts rendering and HID services.
Removing the Home-screen interaction does not itself replace those service responsibilities.

`singleapp/run.py` drives the existing install/FrontBoard helper against an explicit candidate subset of Apple
services. It reports installation and launch errors and does not treat a helper reply or `viewDidAppear` as proof
of a presented frame. The initial 16-label subset plus helper and automatic host-configd timed out during installation:
helper ready at 12.705 s, installation returned no answer after its 120-second wait. A separate list-applications
probe without UI services also did not complete in 100 seconds. Bounded parked-thread stacks show lsd's store
worker synchronously waiting on a container XPC query; the other lsd workers wait on its workloop. This does not
establish a workloop deadlock. These failed startups are not app rendering benchmarks or a validated minimum
service set. `A64SIM_WAITGRAPH_STACKS=lsd,containermanagerd,notifyd` with `A64SIM_WAITGRAPH=20` records up to eight
guest return addresses per live thread plus related workloop owners/servicers, only when selected processes park.
Artifacts: `tools/a64sim/target/singleapp-probes/`.

**Single app on wasmtime, UIKit and SwiftUI [measured, 2026-12-02, macOS arm64].** With the 16-label service set
(notifyd, both cfprefsd, configd_sim, runningboardd, lsd, both containermanagerd, mobilegestalt.xpc, backboardd,
SpringBoard, fontservicesd, systemstatusd, installd, installcoordinationd, sleepd) plus the openurl helper, both
fixtures install through Apple's installer, launch through FrontBoard (SpringBoard runs but nobody opens Home) and
draw their counter through the normal scene lifecycle; a tap on `Increment` (a64view `A64VIEW_TEST_INPUT`, no OS input)
changes `Count: 0` to `Count: 1`, shown in the SFBR frame ring and logged by the app (`counter value=1 source=button`).
This is approach 2; no custom scene host was written. Whether a smaller set suffices was not tested.

| main -> view appeared | Apple simulator | wasmtime | tap -> new frame |
|---|---|---|---|
| UIKit (scene delegate) | 98 ms | 1.96 s | 909 ms |
| SwiftUI `@main App` | 198 ms | 2.72 s | 1058 ms |

Single runs; app-side `uptime_ns` stamps and the viewer's `input-to-frame`, not scan-out. About 14-20x native.
Not included: dyld and services. Fixed startup costs on every boot: LaunchServices store ready 137-180 s after
runner start (cause not found: a 120 s wait plus initialization, no deadlock proven), then the first FrontBoard open
replies after ~30 s, which exceeds the helper's reply wait (run.py then waits for the app's own output).
Reinstalling an installed bundle gave no installd answer in 120 s, so run.py launches an installed app as it is
(`--reinstall` overrides). Host calls this needed that were stubs returning 0: `__stat64_extended` family (libcopyfile
read uninitialized stat), `clonefile*` (installd's staging copy was empty: "Info.plist missing"), `chmod_extended`,
`fchflags`; `ffsctl`/`fsctl` now fail ENOTTY instead of succeeding. Test: `copyfileapp` (native = a64sim).
`A64SIM_WAITGRAPH_STACKS` shows the parked stacks of selected processes. FrontBoard exposes
`FBScene updateSettings:withTransitionContext:` (`userInterfaceStyle`, `interfaceOrientation` settable, round trip
checked) for a future host to switch dark mode / orientation; no live change was run. Language needs an app restart.
Approach 3 research: `tools/a64sim/target/singleapp-probes/scenehost/scenehost-report.txt` (API existence proved, a
scene for an external process not built). Run: `python3 tools/a64sim/demo/singleapp/run.py <App.app> --root $RR
--device <fresh dir> [--viewer]`; build: `tools/a64sim/demo/singleapp/build.sh` (`SINGLEAPP_LIFECYCLE=swiftui`).

Build and run (macOS arm64). The runtime is the one `runtime-fetch.py` downloads, as in x86Sim (no Mac, no Apple
ID; needs `ipsw` and 7-Zip). The suite passes on it (42/42, iOS 27.2 24B8117); with 26 checks it passed the same on
the runtime Xcode installs:

```sh
cargo build --release --manifest-path tools/a64sim/Cargo.toml   # builds tools/a64wasm (CMake + Ninja) too
X86SIM_ROOT=$PWD python3 cli/libexec/arm64/runtime-fetch.py fetch 24B8117   # -> runtimes/ios-27.2-24B8117-arm64
RR="$PWD/runtimes/ios-27.2-24B8117-arm64/RuntimeRoot"
tools/a64sim/target/release/a64sim --root "$RR" <iOS-simulator executable> [args]   # --trace, A64SIM_STATS=1, A64SIM_CACHE=0
A64SIM_JOBS=com.apple.backboardd tools/a64sim/target/release/a64sim --root "$RR" --device <dir> --simhost "$RR/sbin/launchd_sim"
tools/a64wasm/build/a64opcover external/dynarmic/src/dynarmic/frontend/A64/decoder/a64.inc   # after ninja -C tools/a64wasm/build
tools/a64sim/tests/build.sh tools/a64sim/target/tests && tools/a64sim/tests/run.sh "$RR"   # against tests/expected
```

**Limitations [measured or by construction]:** macOS host only (file, socket and sysctl calls pass through to the
host with Darwin layouts; a Linux host needs conversions, as Darling has). No signal delivery. Guest page protections
are not enforced. Each process maps its own view of the shared cache (copy-on-write file mappings natively; a
browser has no mmap, see section 7). WASM-native FP assumes FPCR = 0 (round to nearest, no flush-to-zero); integer
-> FP conversion with another rounding mode is refused.

## 7. What a real iOS Simulator would need

Technical feasibility, separate from licensing:

| area | x86Sim today | in WASM | difficulty |
|---|---|---|---|
| dyld / dyld_sim, shared cache | dyld_sim maps the arm64 shared cache at fixed addresses; `a64_host_main` reserves 5 GB for it and placed Mach-Os (`0x1C0000000-0x300000000`, `host.cpp:1624`) | wasm32's 4 GB cannot hold the window. memory64 can: a64sim's 64 GB memory64 with the cache mapped in runs Apple's dyld_sim and libSystem [measured, section 6] | solved on wasmtime; browsers' memory64 limits not measured |
| translation coverage | dynarmic, full A64 incl. NEON/FP | every IR opcode dynarmic's A64 frontend emits [measured: `a64opcover`, 639 patterns], checked against hardware for integer, memory, control flow, LSE atomics and CASP (one thread), integer NEON incl. saturating (with QC), scalar and vector FP, AES/SHA-256/PMULL/CRC32 | done for what dynarmic decodes; its decoder lacks SQDMLAL, SQRDMLAH, FJCVTZS, FP16 vector arithmetic, BF16, I8MM (section 6) |
| code discovery | translate on demand | a64sim translates on demand in the runtime (native host) [measured]; in a browser the translator must run in the page, producing modules with `WebAssembly.compile` [inference] | medium |
| Swift / ObjC runtimes | run as guest code; native shortcuts for objc_msgSend, conformance scans | as guest code they only need translation coverage; x86Sim's native shortcuts would become WASM-side helpers | medium |
| libsystem, XNU syscalls, Mach traps | Darling's x86 libsystem_kernel + darlingserver (Linux processes, futex, memfd, signals, Unix sockets) | a64sim implements what libSystem start-up, printf and exit need (about 75 functions + 23 dyld_sim helpers, no Mach IPC) [measured]; a simulator process needs Mach ports and IPC between processes, kqueue/workloops, ulock, psynch, threads | **the bulk of the work** |
| processes | launchd_sim spawns the daemons and apps of the boot's job list (`boot-a64.sh`, `A64_JOBS`), which talk over Mach IPC and share memory | one WASM instance per process with shared memories between them; fork/exec, posix_spawn, task ports | very large |
| threads | native threads + per-thread JIT state | WASM threads (Web Workers + SharedArrayBuffer, cross-origin isolation in browsers); exclusives via atomics | medium |
| signals, exceptions | Linux signals, guest handlers | no async interruption inside WASM: polling points or none | hard; partial semantics |
| guest JIT (JavaScriptCore, WebKit) | translated live | run-time translation of new code + making it executable = new WASM modules | hard |
| frameworks (CoreFoundation, Foundation, UIKit, SwiftUI) | Apple's own binaries, unchanged | the same, once the layers below exist | follows the above |
| Metal | MTLSimImplementation -> vkmtl -> mtlvk (Vulkan) | mtlgpu over WebGPU; shaders need a WebGPU-capable AIR translator | large (section 5) |
| browser sandbox | - | no files except what is given, no raw sockets (network through fetch/WebSocket), no shared memory between tabs, memory caps (~4 GB per wasm32 instance, browser limits on memory64) | constrains the design |

**Licensing and redistribution (not technical).** The iOS simulator runtime, its dyld shared cache, frameworks and
metallib shaders are Apple's. x86Sim never ships them: each user downloads Apple's runtime themselves
(`runtime-fetch.py`, `docs/LINUX-BUILD.md`). A browser deployment that served the runtime from a web server would be
redistributing Apple software; a compliant design has the user supply their own runtime (local files read by the
page) and is still subject to Apple's license terms for running the simulator runtime outside Xcode on non-Apple
hardware, which this document does not assess. Nothing in this prototype contains Apple runtime binaries; a64sim
reads the runtime Xcode installed on this Mac in place (on Linux it would be the user's `runtime-fetch.py` download)
and copies nothing from it.

## 8. Answers

1. **Can x86Sim's existing ARM64 translation infrastructure support a WASM backend?** Yes, at the front: dynarmic's
   A64 decoder, IR and generic passes compiled without any backend, and their IR lowered to WASM gave results
   identical to arm64 hardware on 1500 instruction cases and the test programs, at 3.2-3.9x native time. The x64
   backend, block linking, fastmem and the AOT image cannot be reused, and neither can `libarm64jit`'s runtime: it is
   built on guest and native code sharing one address space.
2. **Modify the existing IR/backend or write a separate translator?** A new backend over the unchanged IR, kept
   separate from dynarmic's backends (as done here). dynarmic's backend interface (register allocator, emit-into-
   executable-memory, patchable links, host-call ABI, `A64::Jit`) assumes native machine code; WASM needs structured
   control flow, whole-module emission and import-based calls. Reusing the frontend costs nothing; forcing WASM into
   the backend interface would.
3. **Smallest architecture that runs an ARM64 Mach-O through WASM:** for freestanding programs, a Mach-O reader with
   rebases, dynarmic's frontend, an integer IR -> WASM backend with tail-call block linking, a state block and guest
   window in linear memory, `svc #0x80` mapped to WASI, and a dispatcher: `tools/a64wasm` [measured]. For programs
   linked with libSystem: Apple's own dyld_sim and shared cache in a memory64, translation while running, FP and
   NEON lowering, and a host implementation of the three libraries the simulator takes from its host (about 100 of
   their functions used): `tools/a64sim` [measured, section 6].
4. **What prevents a complete iOS Simulator?** In order of size: the XNU/Mach layer (Darling's role) beyond what one
   process needs (Mach IPC, kqueue/workloops, ulock, threads), which is the largest piece; the multi-process model
   of the simulator (launchd_sim, daemons, apps over Mach IPC); threads and atomics on shared memory; signals; code
   that only appears at run time inside a browser; instructions dynarmic's decoder lacks (FJCVTZS for
   JavaScriptCore, SQDMLAL...); and Metal shaders, whose translator output relies on features WebGPU lacks. The
   address space is not a blocker with memory64 on wasmtime.
5. **What would running entirely in a browser add?** The translator compiled to WASM and run in the page (dynarmic's
   frontend is portable C++; `a64_interp.cpp` already builds for wasm32), emitting modules at run time; memory64 or a
   paged guest address space; Web Workers + SharedArrayBuffer for threads (cross-origin isolation); asynchronous
   GPU waits (`waitUntilCompleted` must yield: JSPI or asyncify); wgpu's WebGPU backend for mtlgpu; files, network
   and input through browser APIs; and a user-supplied Apple runtime.

### Recommended next steps

1. Threads (one wasmtime store per guest thread over a shared memory64, exclusives, LSE atomics and CASP with WASM
   atomics), then Mach ports and `mach_msg` inside one process; then measure how far a real simulator binary (a
   small daemon) gets.
2. The instructions dynarmic's decoder lacks, in its frontend (x86Sim would gain them too): FJCVTZS first
   (JavaScriptCore), then SQDMLAL/SQDMLSL, SQRDMLAH/SQRDMLSH, SQRSHL/UQRSHL.
3. A Linux host for a64sim: Darwin <-> Linux layouts for the passthrough calls (stat, sysctl, fcntl), as Darling has.
4. The translator built for wasm32/wasm64 and run in a browser page; measure browsers' memory64 limits.
5. A WebGPU profile in the AIR translator (no device addresses, no int64, no composite selects), and the VKMTL
   command list on mtlgpu.

## Known limitations of the prototype

- AOT tool (`a64wasm`): FP operations that need the soft-float / crypto helpers stop the run (exit 122; a64sim has
  them); exclusives and LSE atomics assume one thread.
- AOT tool: no dynamic linking; binaries with imports are refused. No `LC_UNIXTHREAD` start-up beyond setting pc.
- a64sim: macOS host; guest processes have separate wasmtime stores and host threads, with cooperative guest pthreads,
  Mach IPC and partial signal support (section 6). Linux/Windows syscall adaptation and the complete iOS GPU path
  remain unfinished.
- Static block discovery: a computed branch to a target nobody pointed at is a miss (AOT exit 121; hybrid
  interprets it, if the interpreter can).
- AOT tool: guest argv is fixed at translation time (`--argv`); the runner's WASI arguments are not read by the guest.
- AOT tool: syscalls exit, read, write, getpid. No signals, no threads.
- Hybrid mode imports the interpreter's memory (512 MB initial) and puts the runtime at 16 MB.
- Measured on macOS/arm64 only. Linux and Windows builds, and the browser, were not run.
- Window mode: in 1 of 5 runs on 2026-11-27 macOS reported the a64run window occluded for all 120 frames (each
  `nextDrawable` waited its 1 s and the guest skipped the frame: 0 presented); the other 4 runs presented 120/120.
  The cause was not found; the offscreen path is unaffected.
