// a64web worker: runs an arm64 iOS-simulator executable through WebAssembly in the browser. Port of
// tools/a64sim/src/main.rs run(): Apple's own dyld_sim and dyld shared cache (served from the user's installed runtime
// by serve.py) in a 16 GB memory64, arm64 translated to wasm modules while it runs (translator.js), the three
// libraries a simulator takes from its host implemented by sys.js. Same start-up as x86Sim's libarm64jit
// (linux/arm64jit/host.cpp a64_host_main): map the executable and dyld_sim, hand dyld_sim the KernelArgs and the
// SyscallHelpers, call _dyld_sim_prepare, then main, then libsystem_c's exit.
//
// Messages in:  {program, args: string[], trace: bool}
// Messages out: stdout/stderr/trace text, guest-written PNG files, then exit/status/stats or error/message/stats.

import { Mem, Arena, MEMORY_PAGES, WINDOW_LO, COMMPAGE, pageUp } from './mem.js';
import * as macho from './macho.js';
import { ServerFs, VIRTUAL_ROOT, VIRTUAL_BIN, DEVICE_HOME } from './vfs.js';
import { Sys, ExitSignal, THREAD_PORT, handler, dataExport, DYLD_HELPERS } from './sys.js';
import { Vm, STATE, K_TPIDRRO } from './vm.js';
import { loadTranslator } from './translator.js';
import { KernelClient } from './kernel-client.js';
import { ExecSignal, importFiles } from './proc.js';

const post = (m) => self.postMessage(m);
const hex = (v) => '0x' + BigInt(v).toString(16);

/** maps an image's segments at vmaddr + slide (copied from the file); returns its mach header's address */
function mapImage(mem, fs, path, img, slide) {
  let mh = 0;
  for (const s of img.segments) {
    const a = s.vmaddr + slide;
    mem.zeroMap(a, s.vmsize);
    if (s.filesize > 0) {
      if (!mem.mapFile(a, s.filesize, img.slice + s.fileoff, (o, n, dst) => fs.read(path, o, n, dst))) {
        throw new Error(`cannot map ${path} ${s.name}`);
      }
      const pageEnd = pageUp(a + s.filesize);
      if (s.vmsize > pageEnd - a) mem.zeroMap(pageEnd, s.vmsize - (pageEnd - a));
    }
    if (s.fileoff === 0 && s.filesize > 0) mh = a;
  }
  return mh;
}

/** the arm64 commpage (moved: see mem.js); returns the cpu capabilities word */
function commpage(mem) {
  const base = COMMPAGE;
  mem.zeroMap(base, 0x4000);
  const ncpu = Math.min(navigator.hardwareConcurrency || 8, 255);
  mem.write(base, new TextEncoder().encode('commpage 64-bit\0'));
  const caps = BigInt(0x20 | 0x100 | 0x400 | 0x2000 | 0x0100_0000 | 0x0200_0000 | 0x0400_0000) | (BigInt(ncpu) << 16n);
  mem.w64(base + 0x10, caps);
  mem.w16(base + 0x1e, 3);
  mem.w32(base + 0x20, Number(caps & 0xffff_ffffn));
  mem.w8(base + 0x22, ncpu);
  mem.write(base + 0x24, Uint8Array.of(14, 14));
  mem.w16(base + 0x26, 64);
  mem.write(base + 0x34, Uint8Array.of(ncpu, ncpu, ncpu, 14));
  mem.w64(base + 0x38, 8n << 30n);
  mem.w32(base + 0x80, 0x1b58_8bb3); // CPUFAMILY_ARM_FIRESTORM_ICESTORM
  return Number(caps & 0xffff_ffffn);
}

/** Device environment matches a64sim/main.rs, with writable device paths private to this Worker. */
function deviceEnv(fs) {
  const sv = `${VIRTUAL_ROOT}/System/Library/CoreServices/SystemVersion.plist`;
  const size = fs.size(sv);
  const plist = size === null ? '' : new TextDecoder().decode(fs.read(sv, 0, size));
  const value = key => plist.split(`<key>${key}</key>`)[1]?.split('<string>')[1]?.split('</string>')[0] ?? '';
  const version = value('ProductVersion'), build = value('ProductBuildVersion');
  const home = DEVICE_HOME, udid = 'A64514A0-0000-4000-8000-000000000001';
  return [
    `HOME=${home}`, `CFFIXED_USER_HOME=${home}`, `TMPDIR=${home}/tmp/`,
    `SIMULATOR_ROOT=${VIRTUAL_ROOT}`, `IPHONE_SIMULATOR_ROOT=${VIRTUAL_ROOT}`,
    `SIMULATOR_SHARED_RESOURCES_DIRECTORY=${home}`, `IPHONE_SHARED_RESOURCES_DIRECTORY=${home}`,
    `SIMULATOR_HOST_HOME=${home}`, `SIMULATOR_LOG_ROOT=${home}/Library/Logs`,
    `SIMULATOR_MEMORY_WARNINGS=${home}/var/run/memory_warning_simulation`,
    `PATH=${VIRTUAL_ROOT}/usr/bin:${VIRTUAL_ROOT}/bin:${VIRTUAL_ROOT}/usr/sbin:${VIRTUAL_ROOT}/sbin`,
    'SIMULATOR_ARCHS=arm64', `SIMULATOR_UDID=${udid}`, 'SIMULATOR_DEVICE_NAME=a64sim',
    `SIMULATOR_RUNTIME_VERSION=${version}`, `SIMULATOR_RUNTIME_BUILD_VERSION=${build}`,
    'SIMULATOR_MODEL_IDENTIFIER=iPhone18,3', 'SIMULATOR_PRODUCT_CLASS=V57',
    'SIMULATOR_MAINSCREEN_WIDTH=1206', 'SIMULATOR_MAINSCREEN_HEIGHT=2622',
    'SIMULATOR_MAINSCREEN_SCALE=3.000000', 'SIMULATOR_MAINSCREEN_PITCH=460.000000',
    'SIMULATOR_LEGACY_ASSET_SUFFIX=iphone', `SIMULATOR_BOOT_TIME=${Math.floor(Date.now() / 1000)}`,
    `SIMULATOR_VERSION_INFO=a64sim - Device: a64sim (${udid}) - Runtime: iOS ${version} (${build})`,
    `XPC_SIMULATOR_LAUNCHD_NAME=com.apple.CoreSimulator.SimDevice.${udid}`,
    'LS_ENABLE_BUNDLE_LOCALIZATION_CACHING=1', 'IOSURFACE_REMOTE_EMULATED=1', 'LANG=en_US.UTF-8',
  ];
}

async function run(request) {
  const { program, args, trace, pid, ppid, files } = request;
  const kernel = new KernelClient(request);
  while (kernel.suspended && !kernel.signal) { kernel.takeBell(); if (kernel.suspended && !kernel.signal) kernel.wait(); }
  const t0 = performance.now();
  const stats = { program, pid };
  const cacheMode = request.cache ?? 'lazy';
  stats.cacheMode = cacheMode;
  const dec = { 1: new TextDecoder(), 2: new TextDecoder() };
  const io = {
    stdout: (b) => post({ type: 'stdout', text: dec[1].decode(b, { stream: true }) }),
    stderr: (b) => post({ type: 'stderr', text: typeof b === 'string' ? b : dec[2].decode(b, { stream: true }) }),
    trace: (t) => post({ type: 'trace', text: t + '\n' }),
    frame: frame => post({ type: 'frame', ...frame }),
  };
  const fs = new ServerFs();
  let vm;
  const finish = () => {
    stats.totalMs = performance.now() - t0;
    stats.fsReadMs = fs.readMs;
    stats.fsReadBytes = fs.readBytes;
    stats.fsRequests = fs.requests;
    stats.dyldCacheReadMs = fs.dyldCacheReadMs;
    stats.dyldCacheReadBytes = fs.dyldCacheReadBytes;
    if (vm) Object.assign(stats, vm.stats, { unsupportedBlocks: vm.unsupported.size });
    if (vm?.sys) stats.threadSwitches = vm.sys.th.switches;
    if (vm?.sys) stats.frames = vm.sys.frames;
    if (vm) {
      stats.memory64Bytes = vm.mem.buffer.byteLength;
      stats.mappedBytes = vm.mem.touched.reduce((n, [lo, hi]) => n + hi - lo, 0);
      Object.assign(stats, vm.mem.cacheStats);
    }
    return stats;
  };
  try {
    // ---- translator, the 16 GB memory64 and the engine
    const [tw, hw] = await Promise.all(['a64translate.wasm', 'a64helpers.wasm'].map(async (f) => {
      const r = await fetch(f);
      if (!r.ok) throw new Error(`${f}: HTTP ${r.status} (build it: tools/a64web/translator/build.sh)`);
      return r.arrayBuffer();
    }));
    const translator = await loadTranslator(tw, hw);
    const pages = BigInt(MEMORY_PAGES);
    let memory;
    try {
      memory = new WebAssembly.Memory({ address: 'i64', initial: pages, maximum: pages });
    } catch (e) {
      throw new Error(`cannot create a 16 GB memory64 (${e.message}): this page needs a browser with WebAssembly memory64`);
    }
    if (!['eager', 'checked', 'lazy'].includes(cacheMode)) throw new Error(`unknown cache mode: ${cacheMode}`);
    const mem = new Mem(memory, cacheMode !== 'eager');
    mem.demandCache = cacheMode === 'lazy';
    vm = new Vm(mem, memory, translator, trace, io.trace);
    const sys = new Sys(vm, fs, io, trace);
    Object.assign(sys, { pid, ppid, kernel });
    importFiles(sys, files);
    vm.sys = sys;
    sys.arena = new Arena();
    stats.setupMs = performance.now() - t0;

    // ---- the thread: pthread_t, TSD (tpidrro_el0), errno, stack
    const caps = commpage(mem);
    const self_ = sys.arena.alloc(mem, 0x4000);
    const tsd = self_ + 0x1000, errnoAt = self_ + 0x800;
    mem.w64(tsd, self_); // slot 0: pthread_self
    mem.w64(tsd + 8, errnoAt); // slot 1: errno pointer
    mem.w64(tsd + 24, THREAD_PORT); // slot 3: mach thread self
    const stack = sys.arena.alloc(mem, sys.stackSize);
    const stackTop = Math.floor((stack + sys.stackSize - 0x100) / 16) * 16;
    Object.assign(sys, { self_, tsd, errnoAt, stackTop });
    vm.stackTop = stackTop;
    mem.w64(STATE + K_TPIDRRO, tsd);
    sys.th.addMain();

    // ---- stub dylibs for the three host libraries, from the cache placeholders' export tries; files of the page
    const cacheDir = `${VIRTUAL_ROOT}/System/Library/Caches/com.apple.dyld`;
    const cache = macho.Cache.open(fs, `${cacheDir}/dyld_sim_shared_cache_arm64`);
    let nfunc = 0;
    for (const lib of ['kernel', 'platform', 'pthread']) {
      const install = `/usr/lib/system/libsystem_${lib}.dylib`;
      const at = cache.image(install);
      if (at === null) throw new Error(`${install} is not in the cache`);
      const funcs = [], data = [];
      for (const name of cache.exports(at).keys()) {
        const bytes = dataExport(name, caps);
        if (bytes) data.push([name, bytes]);
        else funcs.push([name, sys.addThunk(name, handler(name))]);
      }
      nfunc += funcs.length;
      const path = `/a64web-stubs/libsystem_${lib}.dylib`;
      sys.addMemFile(path, macho.stubDylib(install, funcs, data, cache.platform()));
      sys.stubFiles.set(install, path);
    }
    if (trace) io.trace(`a64sim: stub dylibs: ${nfunc} functions in /a64web-stubs`);

    // ---- dyld_sim's SyscallHelpers: version 18, then one "svc #i; ret" stub per helper
    const n = DYLD_HELPERS.length;
    const code = sys.arena.alloc(mem, 8 * n);
    const vt = sys.arena.alloc(mem, 8 * (n + 1));
    mem.w64(vt, 18);
    DYLD_HELPERS.forEach(([name, f], k) => {
      const i = sys.addThunk(`dyld_sim helper ${name}`, f);
      mem.w32(code + 8 * k, (0xd400_0001 | (i << 5)) >>> 0);
      mem.w32(code + 8 * k + 4, 0xd65f_03c0);
      mem.w64(vt + 8 * (k + 1), code + 8 * k);
    });
    sys.imageInfos = sys.arena.alloc(mem, 0x1000);
    mem.w32(sys.imageInfos, 17);

    // ---- the executable (at its link address) and dyld_sim (anywhere)
    const exe = request.path ?? `${VIRTUAL_BIN}/${program}`;
    sys.imagePath = exe;
    const exeSize = fs.size(exe);
    if (exeSize === null) throw new Error(`${exe}: no such program on the server`);
    const mainImg = macho.parse(fs.read(exe, 0, exeSize));
    if (mainImg.lo() < WINDOW_LO) throw new Error(`${exe}: segments below ${hex(WINDOW_LO)} (not a 64-bit PIE executable with __PAGEZERO)`);
    const mainMh = mapImage(mem, fs, exe, mainImg, 0);
    const dyldPath = `${VIRTUAL_ROOT}/usr/lib/dyld_sim`;
    const dyldImg = macho.parse(fs.read(dyldPath, 0, fs.size(dyldPath)));
    const dyldBase = sys.arena.alloc(mem, dyldImg.hi() - dyldImg.lo());
    const slide = dyldBase - dyldImg.lo();
    const dyldMh = mapImage(mem, fs, dyldPath, dyldImg, slide);
    if (dyldImg.unixthreadPc === null) throw new Error('dyld_sim has no LC_UNIXTHREAD');
    const dyldEntry = dyldImg.unixthreadPc + slide;

    // ---- KernelArgs as dyld_sim expects them: mainExecutable, argc, argv..., 0, envp..., 0, apple..., 0
    const argv = request.argv ?? [exe, ...args];
    const env = request.env ?? [`DYLD_ROOT_PATH=${VIRTUAL_ROOT}`, `DYLD_SHARED_CACHE_DIR=${cacheDir}/`, ...deviceEnv(fs)];
    const apple = [`executable_path=${exe}`, 'stack_guard=0x5a5a5a5a5a5a5a00', 'malloc_entropy=0x1234567,0x89abcdef',
                   'ptr_munge=0x0'];
    const words = [mainMh, argv.length];
    for (const s of argv) words.push(mem.putCstr(sys.arena, s));
    words.push(0);
    const envAt = words.length;
    for (const s of env) words.push(mem.putCstr(sys.arena, s));
    words.push(0);
    const appleAt = words.length;
    for (const s of apple) words.push(mem.putCstr(sys.arena, s));
    words.push(0);
    const ka = sys.arena.alloc(mem, 8 * words.length);
    words.forEach((w, i) => mem.w64(ka + 8 * i, w));
    const [gargv, genvp, gapple] = [ka + 16, ka + 8 * envAt, ka + 8 * appleAt];
    const glue = sys.arena.alloc(mem, 16);
    const argc = argv.length;
    stats.loadMs = performance.now() - t0 - stats.setupMs;

    // ---- _dyld_sim_prepare(argc, argv, envp, apple, mainExecutableMH, dyldMH, dyldSlide, helpers, &glue) -> main
    const tRun = performance.now();
    let status;
    try {
      const mainFn = vm.callGuest(dyldEntry, [argc, gargv, genvp, gapple, mainMh, dyldMh, slide, vt, glue]);
      if (trace) io.trace(`a64sim: dyld_sim prepared; main at ${hex(mainFn)}`);
      if (mainFn === 0n) throw new Error('_dyld_sim_prepare returned no main');
      stats.dyldMs = performance.now() - tRun;
      post({ type: 'process-ready', stats: finish() });
      status = Number(BigInt.asIntN(32, vm.callGuest(mainFn, [argc, gargv, genvp, gapple])));
      // exit(status) of libsystem_c: atexit handlers and stdio flush, then __exit (sys.js h_exit)
      const libcAt = cache.image('/usr/lib/system/libsystem_c.dylib');
      const exit = libcAt === null ? null : cache.exports(libcAt).get('_exit');
      if (exit) vm.callGuest(exit, [BigInt.asUintN(64, BigInt(status))]);
    } catch (e) {
      if (!(e instanceof ExitSignal)) throw e;
      status = e.code;
    }
    stats.runMs = performance.now() - tRun;
    sys.syncSharedFiles();
    for (const [path, node] of fs.files) {
      if (/\.(png|bgra|ring)$/.test(path) && !node.stat.isdir) post({ type: 'file', path, bytes: node.bytes.subarray(0, node.stat.size) });
    }
    post({ type: 'exit', status, stats: finish() });
  } catch (e) {
    if (e instanceof ExecSignal) { post({ type: 'exec', stats: finish() }); return; }
    post({ type: 'error', message: e.stack || String(e), stats: finish() });
  }
}

self.onmessage = (ev) => run(ev.data);
