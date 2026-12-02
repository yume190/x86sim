// Synchronous lazy-cache faults, including translated scalar/SIMD accesses and failed reads.
// Run against serve.py with a translator built from this source. PLAYWRIGHT_MODULE/CHROMIUM match test.mjs.
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE ? pathToFileURL(process.env.PLAYWRIGHT_MODULE).href : 'playwright');
const browser = await chromium.launch({ headless: true, ...(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {}) });
try {
  const page = await browser.newPage();
  await page.goto(process.argv[2] ?? 'http://127.0.0.1:8000/');
  const result = await page.evaluate(async () => {
    const { Mem, PAGE, WINDOW_LO, MEMORY_PAGES } = await import('./mem.js');
    const { Vm, STATE, K_BUDGET, EXIT_PC } = await import('./vm.js');
    const { loadTranslator } = await import('./translator.js');
    const { handler } = await import('./sys.js');
    const bytes = await Promise.all(['a64translate.wasm', 'a64helpers.wasm'].map(p => fetch(p).then(r => r.arrayBuffer())));
    const translator = await loadTranslator(...bytes);
    const baselineUrl = new URL(location.href).searchParams.get('baseline');
    let defaultOutputIdentical = true;
    if (baselineUrl) {
      const baseline = await loadTranslator(await fetch(baselineUrl).then(r => r.arrayBuffer()), bytes[1]);
      for (const words of [[0xf9400020, 0xd65f03c0], [0xf9000020, 0xd65f03c0], [0x3dc00020, 0xd65f03c0]]) {
        const read = at => words[Number((at - BigInt(WINDOW_LO)) / 4n)] ?? null;
        const before = baseline.translate(BigInt(WINDOW_LO), read).wasm;
        const after = translator.translate(BigInt(WINDOW_LO), read).wasm;
        defaultOutputIdentical &&= before.length === after.length && before.every((b, i) => b === after[i]);
      }
    }
    const memory = new WebAssembly.Memory({ address: 'i64', initial: BigInt(MEMORY_PAGES), maximum: BigInt(MEMORY_PAGES) });
    const m = new Mem(memory, true, PAGE);
    const vm = new Vm(m, memory, translator, false, () => {});
    const call = (pc, args) => {
      args.forEach((v, i) => vm.setX(i, v));
      vm.setX(30, EXIT_PC); vm.setPc(BigInt(pc)); m.w32(STATE + K_BUDGET, 0x7fffffff);
      while (vm.pc() !== EXIT_PC) vm.funcs[vm.blockAt(vm.pc())]();
      return vm.x(0);
    };
    const file = { path: '/RuntimeRoot/System/Library/Caches/com.apple.dyld/dyld_sim_shared_cache_arm64', size: 3 * PAGE };
    let reads = 0, fail = false;
    const readInto = (off, n, dst) => { reads++; if (fail) return 0; dst.fill(0x5a); return n; };
    const map = (at, n = 3 * PAGE) => m.mapFile(at, n, 0, readInto, file);
    const at = WINDOW_LO;
    const code = at + 0x100000;
    // LDR x0,[x1]; RET. The cache starts absent; only translated code performs this read.
    m.w32(code, 0xf9400020); m.w32(code + 4, 0xd65f03c0);
    map(at);
    const loaded = call(code, [0, at]);
    const scalar = loaded === 0x5a5a5a5a5a5a5a5an && reads === 1;
    // STR x0,[x1]; RET, straddling two absent pages. Untouched bytes must retain their file contents.
    const store = code + 0x100;
    m.w32(store, 0xf9000020); m.w32(store + 4, 0xd65f03c0);
    call(store, [0x1122334455667788n, at + 2 * PAGE - 4]);
    const crossingStore = reads === 3 && m.r64(at + 2 * PAGE - 4) === 0x1122334455667788n
      && m.r8(at + PAGE) === 0x5a && m.r8(at + 3 * PAGE - 1) === 0x5a;
    // Remap must invalidate old residency and discard private modifications.
    map(at);
    const remap = m.r64(at + 2 * PAGE - 4) === 0x5a5a5a5a5a5a5a5an;
    m.zeroMap(at + PAGE, PAGE);
    const unmap = m.r64(at + PAGE) === 0n && m.r8(at) === 0x5a;
    // A failed read cannot publish residency; the translated load must throw, then retry correctly.
    map(at); fail = true;
    let threw = false;
    try { call(code, [0, at]); } catch (e) { threw = /short cache fault read/.test(e.message); }
    const unpublished = m.absent[at / PAGE] === 1;
    fail = false;
    const recovered = call(code, [0, at]) === 0x5a5a5a5a5a5a5a5an;
    // LDR q0,[x1]; RET straddles two absent pages as well.
    const simdCode = code + 0x200;
    m.w32(simdCode, 0x3dc00020); m.w32(simdCode + 4, 0xd65f03c0);
    map(at); const before = reads;
    call(simdCode, [0, at + PAGE - 8]);
    const simd = reads - before === 2;
    // Hosted memcpy must fault its source too; translated checks cannot protect JS reading raw guest memory.
    map(at);
    const dst = code + 0x1000, args = [dst, at, 16];
    handler('_memmove')({ mem: m, xn: i => args[i], x: i => BigInt(args[i]), ret: () => {} });
    const hostCopy = m.r64(dst) === 0x5a5a5a5a5a5a5a5an;
    m.mapFile(at, 2 * PAGE, 0, readInto, { ...file, size: PAGE + 7 });
    const remapAbsent = m.absent[at / PAGE] === 1;
    const fileTail = m.r8(at + PAGE + 6) === 0x5a && m.r8(at + PAGE + 7) === 0
      && m.r8(at + 2 * PAGE - 1) === 0;
    map(at); m.w8(at, 0x42); m.ensure(at + PAGE, PAGE);
    const hostWrite = m.r8(at) === 0x42 && m.r8(at + 1) === 0x5a;
    return { scalar, crossingStore, remap, unmap, threw, unpublished, recovered, simd, hostCopy,
      remapAbsent, fileTail, hostWrite, defaultOutputIdentical };
  });
  for (const [test, passed] of Object.entries(result)) assert.equal(passed, true, test);
  console.log(JSON.stringify(result));
} finally { await browser.close(); }
