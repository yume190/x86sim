// Run against serve.py. Holds eight independent 16 GiB memory64 Workers, committing 64 MiB in each.
import { spawnSync } from 'node:child_process';
import { pathToFileURL } from 'node:url';
const name = process.env.PLAYWRIGHT_MODULE;
const { chromium } = await import(name ? pathToFileURL(name).href : 'playwright');
const browser = await chromium.launch({ headless: true, ...(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {}) });
try {
  const page = await browser.newPage();
  await page.goto(process.argv[2] ?? 'http://127.0.0.1:8000/');
  const cdp = await browser.newBrowserCDPSession();
  const rss = async () => {
    const { processInfo } = await cdp.send('SystemInfo.getProcessInfo');
    const ids = processInfo.filter(p => p.type === 'renderer').map(p => String(p.id));
    return spawnSync('ps', ['-o', 'pid=,rss=,vsz=', '-p', ids.join(',')], { encoding: 'utf8' }).stdout.trim();
  };
  console.log(JSON.stringify({ stage: 'baseline', rendererPidRssVszKiB: await rss() }));
  const results = await page.evaluate(async () => {
    const code = `let memory; onmessage=({data})=>{try{if(data==='allocate') memory=new WebAssembly.Memory({address:'i64',initial:262144n,maximum:262144n}); else new Uint8Array(memory.buffer,0,64*1024*1024).fill(0x5a); postMessage({ok:true,bytes:memory.buffer.byteLength});}catch(e){postMessage({ok:false,error:String(e)});}}`;
    const url = URL.createObjectURL(new Blob([code], { type: 'text/javascript' }));
    const workers = [], results = [];
    window.__memoryProbe = { workers, url };
    for (let i = 0; i < 8; i++) {
      const worker = new Worker(url); workers.push(worker);
      const result = await new Promise((resolve, reject) => { worker.onmessage = e => resolve(e.data); worker.onerror = reject; worker.postMessage('allocate'); });
      results.push(result); if (!result.ok) break;
    }
    return results;
  });
  console.log(JSON.stringify({ stage: 'reserved', workers: results, rendererPidRssVszKiB: await rss() }));
  const committed = await page.evaluate(async () => {
    const out = [];
    for (const worker of window.__memoryProbe.workers) out.push(await new Promise((resolve, reject) => {
      worker.onmessage = e => resolve(e.data); worker.onerror = reject; worker.postMessage('commit');
    }));
    return out;
  });
  console.log(JSON.stringify({ stage: 'committed', bytesWrittenPerWorker: 64 * 2 ** 20, workers: committed, rendererPidRssVszKiB: await rss() }));
  await page.evaluate(() => { for (const w of window.__memoryProbe.workers) w.terminate(); URL.revokeObjectURL(window.__memoryProbe.url); });
} finally { await browser.close(); }
