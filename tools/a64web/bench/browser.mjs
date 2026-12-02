// Usage: PLAYWRIGHT_MODULE=... CHROMIUM=... node browser.mjs URL cases.json [V8 flags]
// Runs the real page's kernel/guest Workers, collecting their unmodified output and timing messages.
import { readFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE ? pathToFileURL(process.env.PLAYWRIGHT_MODULE).href : 'playwright');
const cases = JSON.parse(await readFile(process.argv[3], 'utf8'));
const flags = process.argv[4] || '';
const browser = await chromium.launch({ headless: true, executablePath: process.env.CHROMIUM,
  args: flags ? [`--js-flags=${flags}`] : [] });
const browserPids = [];
try {
  const cdp = await browser.newBrowserCDPSession();
  const version = await cdp.send('Browser.getVersion');
  const { processInfo } = await cdp.send('SystemInfo.getProcessInfo');
  browserPids.push(...processInfo.filter(p => p.type === 'browser').map(p => Number(p.id)));
  console.log(JSON.stringify({ engine: 'chrome', version, flags, browserPids }));
  await cdp.detach();
  const page = await browser.newPage();
  await page.goto(process.argv[2]);
  for (const spec of cases) {
    for (let repeat = 0; repeat < (spec.repeats ?? 2); repeat++) {
      const start = performance.now();
      const result = await page.evaluate(spec => new Promise((resolve, reject) => {
        const worker = new Worker('/kernel.js', { type: 'module' });
        let stdout = '', stderr = '', ready = null;
        const timer = setTimeout(() => { worker.terminate(); reject(new Error('guest timeout')); }, 600000);
        worker.onerror = e => { clearTimeout(timer); worker.terminate(); reject(new Error(e.message)); };
        worker.onmessage = ({data: m}) => {
          if (m.type === 'stdout') stdout += m.text;
          else if (m.type === 'stderr') stderr += m.text;
          else if (m.type === 'process-ready') ready = m.stats;
          else if (m.type === 'exit' || m.type === 'error') {
            clearTimeout(timer); worker.terminate();
            resolve({ type: m.type, status: m.status, message: m.message, stats: m.stats, ready, stdout, stderr });
          }
        };
        worker.postMessage({ program: spec.program, args: spec.args || [], trace: false });
      }), spec);
      const s = result.stats;
      console.log(JSON.stringify({ engine: 'chrome', flags, program: spec.program, args: spec.args || [], repeat,
        wallMs: performance.now() - start, ...result,
        withoutCacheMs: s.totalMs - s.dyldCacheReadMs,
        residualMs: s.totalMs - s.fsReadMs - s.translateMs - s.compileMs }));
      if (result.type !== 'exit' || result.status !== 0) process.exitCode = 1;
    }
  }
} finally {
  await browser.close();
  for (const pid of browserPids) {
    try { process.kill(pid, 'SIGTERM'); }
    catch (e) { if (e.code !== 'ESRCH') throw e; }
  }
  console.log(JSON.stringify({ cleanup: 'Chromium closed; SIGTERM by PID if still alive', browserPids }));
}
