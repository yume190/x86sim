// Compare hot translated memory accesses with and without the browser residency table checks.
// Run against serve.py; PLAYWRIGHT_MODULE and CHROMIUM follow test.mjs.
import { pathToFileURL } from 'node:url';
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE ? pathToFileURL(process.env.PLAYWRIGHT_MODULE).href : 'playwright');
const browser = await chromium.launch({ headless: true, ...(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {}) });
try {
  const page = await browser.newPage();
  await page.goto(process.argv[2] ?? 'http://127.0.0.1:8000/');
  console.log(JSON.stringify(await page.evaluate(async () => {
    const { Mem, WINDOW_LO, MEMORY_PAGES } = await import('./mem.js');
    const { Vm, STATE, K_BUDGET, EXIT_PC } = await import('./vm.js');
    const { loadTranslator } = await import('./translator.js');
    const bytes = await Promise.all(['a64translate.wasm', 'a64helpers.wasm'].map(p => fetch(p).then(r => r.arrayBuffer())));
    const translator = await loadTranslator(...bytes);
    const memory = new WebAssembly.Memory({ address: 'i64', initial: BigInt(MEMORY_PAGES), maximum: BigInt(MEMORY_PAGES) });
    const mem = new Mem(memory);
    const data = WINDOW_LO, pc = WINDOW_LO + 0x10000, loads = 16;
    mem.w64(data, 1n);
    let end = pc;
    for (let i = 0; i < loads; i++) {
      mem.w32(end, 0xf9400023); end += 4; // LDR x3,[x1]
      mem.w32(end, 0x8b030000); end += 4; // ADD x0,x0,x3
    }
    mem.w32(end, 0xf1000442); end += 4; // SUBS x2,x2,#1
    mem.w32(end, (0x54000001 | (((pc - end) / 4 & 0x7ffff) << 5)) >>> 0); end += 4; // B.NE loop
    mem.w32(end, 0xd65f03c0);
    const engines = [false, true].map(checked => {
      mem.lazyCache = checked;
      const vm = new Vm(mem, memory, translator, false, () => {});
      return { checked, vm, samples: [] };
    });
    const run = (engine, iterations) => {
      const { vm, checked } = engine;
      mem.lazyCache = checked;
      // Two VMs share the memory here, so restore this VM's PC hash entries before calling it.
      for (const [at, index] of vm.known) vm.hashInsert(at, index);
      vm.setPc(BigInt(pc)); vm.setX(0, 0); vm.setX(1, data); vm.setX(2, iterations); vm.setX(30, EXIT_PC);
      mem.w32(STATE + K_BUDGET, 0x7fffffff);
      const t0 = performance.now();
      while (vm.pc() !== EXIT_PC) vm.funcs[vm.blockAt(vm.pc())]();
      const elapsed = performance.now() - t0;
      if (vm.x(0) !== BigInt(iterations * loads)) throw new Error('incorrect benchmark sum');
      return elapsed;
    };
    for (const engine of engines) run(engine, 100000);
    const iterations = 1000000;
    for (let round = 0; round < 9; round++) {
      for (const engine of (round % 2 ? [...engines].reverse() : engines)) engine.samples.push(run(engine, iterations));
    }
    const med = xs => [...xs].sort((a, b) => a - b)[Math.floor(xs.length / 2)];
    const result = engines.map(e => ({ checked: e.checked, samplesMs: e.samples, medianMs: med(e.samples) }));
    return { accesses: iterations * loads, result, extraNsPerAccess: (result[1].medianMs - result[0].medianMs) * 1e6 / (iterations * loads) };
  })));
} finally { await browser.close(); }
