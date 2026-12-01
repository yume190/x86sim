# a64web: a64sim in a browser tab

Runs an arm64 iOS-simulator executable through WebAssembly inside a web page: Apple's own `dyld_sim` and dyld shared
cache, arm64 code translated to wasm modules while it runs, libsystem_kernel/platform/pthread implemented in
JavaScript. It is tools/a64sim (docs/WASM.md section 6) with the host side ported to JS and the translator compiled to
wasm32; nothing runs natively except the static file server.

| file | what |
|---|---|
| `translator/build.sh` | builds `build/a64translate.wasm` (tools/a64wasm's dynamic translator + dynarmic's A64 frontend, wasm32-wasip1, wasm exceptions) and `build/a64helpers.wasm` (`helpers.wat`: the v128 helper imports) |
| `web/translator.js` | loads both; `translate(pc, readWord)`, `runtimeWasm()`, `helperImports(memory)` |
| `web/main.js` | one guest process Worker: executable/dyld loading, device environment, guest entry/exit |
| `web/vm.js`, `mem.js`, `macho.js`, `sys.js` | ports of `vm.rs`, `mem.rs`, `macho.rs`, `sys.rs` |
| `web/thread.js`, `kq.js`, `mach.js` | green threads, synchronization, kqueues/workloops/process events, and Mach IPC |
| `web/vfs.js`, `io.js` | read-only runtime files via synchronous XHR, ephemeral writable device files, directory/metadata host calls |
| `web/kernel.js`, `kernel-client.js`, `proc.js`, `mach-broker.js` | session supervisor, synchronous mailbox RPC, spawn/wait/signals, shared IPC namespaces and rights |
| `web/cg.js` | SimFramebuffer Linux traps and SFBR ring presentation |
| `web/index.html` | the page: choose a program, run, stdout/stderr, timings, comparison with arm64 hardware |
| `serve.py` | static server, 127.0.0.1 only (python3 standard library) |

Each `Vm` compiles and instantiates the translator's pure helper runtime once, sharing its exports as `rt` with
every batch. Batch modules are position independent: each instance imports its table offset as `env.table_base`.

Mach receive ports may belong to multiple port sets. Insert preserves existing memberships and reports duplicates;
extract and port-set destruction remove only the selected membership, while move replaces all memberships.

## Build and run

```sh
X=$PWD   # the repo
sh tools/a64web/translator/build.sh $X/third_party/wasi-sdk-34.0-arm64-macos $X/external/dynarmic $X/third_party/boost_1_86_0
sh tools/a64sim/tests/build.sh tools/a64sim/target/tests            # includes hello, neonfp, threads, mach, cgdraw (iOS-simulator SDK)
python3 tools/a64web/serve.py --root "<RuntimeRoot>" [--port 8000]   # then open http://127.0.0.1:8000/
```

`<RuntimeRoot>` is `<Bundle Path of the runtime>/Contents/Resources/RuntimeRoot` (`xcrun simctl runtime list -v` on a
Mac; on Linux the user's own `runtime-fetch.py` download). The build needs wasi-sdk 34, the dynarmic submodule (with
mcl and fmt), boost headers and wasm-tools (`$WASM_TOOLS`, `wasm-tools` on PATH, else `third_party/bin/wasm-tools`); it
builds on Linux the same way. `serve.py` options: `--bin` (guest executables, default `tools/a64sim/target/tests`),
`--expected` (default `tools/a64sim/tests/expected`), `--dist` (default `tools/a64web/build`), `--frameworks` (default
`host/simfb/arm64`, mounted read-only as `/Frameworks`). SimFramebuffer must be built by the Linux toolchain.

With the server running, `node tools/a64web/test.mjs http://127.0.0.1:8000/` exercises the page's eight programs in
headless Chromium, prints each run's stdout/status/timings, and fails if it differs from the reference. Append program
names after the URL to run a subset. `cgdraw` also compares its displayed PNG byte for byte with
`/bin/cgdraw.a64sim.png` (place the a64sim reference under the `--bin` directory first), checks its 400×300 dimensions,
and saves screenshot proof to `/tmp/a64web-cgdraw.png` and the guest PNG to `/tmp/a64web-cgdraw-browser.png`.
Override those paths with `A64WEB_SCREENSHOT` and `A64WEB_PNG`.
`simfb` also compares `/bin/simfb.a64sim.bgra` byte for byte, independently checks canvas pixels against that BGRA,
and saves `/tmp/a64web-simfb.png` plus `/tmp/a64web-simfb-browser.bgra` (override with `A64WEB_SIMFB_SCREENSHOT` and
`A64WEB_BGRA`). `spawn` and `portsreg` sample the Chromium renderer's RSS every 100 ms using the testing host's `ps`.
Install Playwright and Chromium in the testing environment first; `PLAYWRIGHT_MODULE` can point to an existing
Playwright module entry point, and `CHROMIUM` can select an installed Chromium executable.

## Browsers

Needs WebAssembly memory64, tail calls, SIMD128 and the standard exception handling (`try_table`). Tested: Chromium
150 (headless). Safari and Firefox: not tested.

## Memory

Each process owns one memory64 of 16 GiB (262144 pages; the native a64sim uses 64 GiB).

| range | what |
|---|---|
| 0 - 4 GB | runtime state (CpuState at 0x10000, pc hash table at 0x100000); no guest access |
| 4 GB - | the executable at its link address |
| 0x1C0000000 - 0x300000000 | the dyld shared cache (dyld_sim maps it at its fixed addresses) |
| 12 GB - 16 GB | arena: dyld_sim, stacks, anonymous mappings |
| 0x3FFFFC000 | the arm64 commpage (natively 0xFFFFFC000: the translator moves those accesses, `A64WASM_COMMPAGE_AT`) |

The browser copies the 3.7 GB shared cache into each process's memory through the server. The page reports each
process's memory64 reservation and union of mapped guest ranges; mapped bytes are logical ranges, not an RSS
measurement. `memory-probe.mjs` separately measures reservations and renderer RSS. On the tested Chromium, eight
Workers simultaneously reserved 16 GiB each; writing 64 MiB in each raised renderer RSS by 512 MiB. This establishes
that multiple 16 GiB reservations work; it does not claim a maximum Worker count. Every process maps its own runtime
cache, so actual concurrent guest workloads consume several GiB per process. Exit and exec terminate the old Worker.

## Drawing with Apple's frameworks

Choose `cgdraw` to run CoreGraphics, CoreText and ImageIO entirely as translated guest code. CoreText reads the
installed runtime's fonts (including `System/Library/Fonts/Core/Helvetica.ttc`) through the same read-only mount as
the shared cache. The Worker supplies a64sim's device environment, with `SIMULATOR_ROOT=/RuntimeRoot`, `HOME` and
`SIMULATOR_SHARED_RESOURCES_DIRECTORY` at `/Device/data`, and a private writable `tmp` directory. Runtime version
and build come from the runtime's `SystemVersion.plist`.

The guest writes `/Device/data/tmp/cgdraw.png` through normal open/write/rename calls. Device files and `/tmp` live
only in that Worker's memory; no guest writes reach the static server or the host filesystem. At process exit the
Worker sends the actual PNG bytes to the page, which displays them as a Blob image beside stdout. The page fetches
the a64sim PNG only for comparison. Starting another run discards the prior device filesystem.

## SimFramebuffer display ring

`simfb` loads the Linux-built `/Frameworks/SimFramebuffer.framework/SimFramebuffer`, presents an IOSurface, and
writes `/Device/data/tmp/simfb.ring` plus a BGRA dump. Writable MAP_SHARED mappings are tracked and copied back to
their virtual file on host reads, unmap, process exit, and publisher wake. The framework's `svc #0xfffe` uses Linux
x86_64 syscall numbers: FUTEX_WAKE reads the latest SFBR slot and posts its actual BGRA pixels to the page;
MADV_REMOVE clears the mapped range and backing bytes. The ring reader honors slot size, row stride, latest slot,
and sequence markers. A canvas converts BGRA to RGBA; the comparison dump is never used to paint the frame.

## Apple's runtime

The runtime, its shared cache and dyld_sim are Apple's. `serve.py` serves the copy installed on this machine to this
machine only (127.0.0.1, loopback Host headers only); nothing is copied into the repo or redistributed. A page served
to other people would be redistributing Apple software.

## Limits

Guest signal handlers, host sockets and a translation/compiled-module cache are unavailable. Termination signals
and SIGCONT are process state in the supervisor. Runtime and executable mounts are read-only. Device files and `/tmp`
are writable in memory. `sysctl`/`getuid`/`getrlimit`/boot time are constants recorded on the development Mac
(`web/sys.js`). Guest threads run on one Worker with a 20,000-block budget, preserving CPU/TSD/
errno state and clearing the exclusive monitor when switching. Blocking host calls rewind the `svc` and retry it
after wakeup or timeout. The scheduler parks on the supervisor's shared doorbell with `Atomics.wait`. Kqueues poll
virtual file readiness, timers, Mach ports and process lifecycle; workqueue and workloop callbacks run as guest
green threads. Mach ports/messages/rights are broker state with a separate name space for each process. Spawned
processes inherit descriptor snapshots; the writable filesystem is still private to each Worker, so this does not
provide general shared filesystem semantics between processes.

## Processes and Mach broker

The page starts a session supervisor Worker (`kernel.js`). It owns the process table, PID allocation, wait statuses,
exec generation counters and an authoritative Mach broker. Each process has its own Worker, memory64, translator
table, guest threads, descriptor table and mailbox. Spawn copies registered send rights and the chosen bootstrap
right into the child namespace. SETEXEC replaces the Worker while preserving the PID and IPC space; EVFILT_PROC
reports NOTE_EXEC and NOTE_EXIT/NOTE_EXITSTATUS, and waitpid reaps the same status.

Mach handlers take a FIFO broker transaction, copy the serializable kernel state into the calling Worker, perform
the atomic operation using that Worker's guest memory, and commit state plus receiver doorbells. This reuses the
descriptor/rights implementation without exposing guest pointers to another memory. It transfers whole IPC state
per transaction, so large queues add copying cost. Inline/OOL message payloads and carried rights cross processes;
names, registered ports and reply-port caches retain task/thread ownership. Restartable send+receive clears its send
half before blocking. RPC responses grow their shared mailbox when needed and retrieve the completed response by
token, without replaying mutations.

Each process doorbell is a SharedArrayBuffer containing generation, pending signal, suspension and live-process
count. The supervisor increments the generation and calls Atomics.notify on messages, exec, exit and resume. A
blocked guest can therefore wake without servicing its own JavaScript event loop. COOP/COEP is required and supplied
by serve.py. Unexpected Worker failures fail the session; normal process exit releases IPC rights and wakes waiters.
