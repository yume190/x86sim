// Run after serve.py starts. Requires Playwright and its Chromium (or CHROMIUM executable).
// PLAYWRIGHT_MODULE may name an installed Playwright module's absolute entry point.
// cgdraw writes screenshot proof to A64WEB_SCREENSHOT and guest PNG bytes to A64WEB_PNG (defaults below).
import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';
import { spawnSync } from 'node:child_process';
const moduleName = process.env.PLAYWRIGHT_MODULE;
const { chromium } = await import(moduleName ? pathToFileURL(moduleName).href : 'playwright');
const browser = await chromium.launch({ headless: true, ...(process.env.CHROMIUM ? { executablePath: process.env.CHROMIUM } : {}) });
try {
  const page = await browser.newPage();
  await page.addInitScript(() => {
    const NativeWorker = window.Worker;
    window.Worker = class extends NativeWorker {
      constructor(...args) {
        super(...args);
        this.addEventListener('message', ({ data }) => {
          if (data.type === 'file' && data.path.endsWith('.bgra')) window.__guestBgra = Array.from(data.bytes);
          if (data.type === 'exit' || data.type === 'error') window.__guestStats = data.stats;
        });
      }
    };
  });
  const url = process.argv[2] ?? 'http://127.0.0.1:8000/';
  for (const program of (process.argv.length > 3 ? process.argv.slice(3) : ['hello', 'neonfp', 'threads', 'mach', 'cgdraw', 'simfb', 'spawn', 'portsreg'])) {
    await page.goto(url);
    await page.selectOption('#program', program);
    let sampling = null, memory = null;
    if (process.env.A64WEB_SAMPLE_MEMORY === '1' || ['spawn', 'portsreg'].includes(program)) {
      const cdp = await browser.newBrowserCDPSession();
      const { processInfo } = await cdp.send('SystemInfo.getProcessInfo');
      await cdp.detach();
      const pids = processInfo.filter(p => p.type === 'renderer').map(p => String(p.id));
      const rss = () => spawnSync('ps', ['-o', 'rss=', '-p', pids.join(',')], { encoding: 'utf8' }).stdout
        .trim().split(/\s+/).reduce((n, value) => n + Number(value || 0), 0);
      memory = { rendererPids: pids, baselineRssKiB: rss(), peakRssKiB: 0, intervalMs: 100 };
      sampling = setInterval(() => { memory.peakRssKiB = Math.max(memory.peakRssKiB, rss()); }, memory.intervalMs);
    }
    try {
      await page.click('#run');
      await page.waitForFunction(() => document.body.dataset.done || ['failed'].includes(document.querySelector('#state').textContent)
        || document.querySelector('#state').textContent.startsWith('worker error:'), null, { timeout: 180000 });
    } finally { clearInterval(sampling); }
    const result = await page.evaluate(() => ({
      state: document.querySelector('#state').textContent,
      result: document.querySelector('#result').textContent,
      stdout: document.querySelector('#stdout').textContent,
      stderr: document.querySelector('#stderr').textContent,
      done: document.body.dataset.done,
      stats: [...document.querySelectorAll('#stats tr')].map(tr => [...tr.children].map(td => td.textContent)),
      processStats: window.__guestStats?.processes,
    }));
    console.log(JSON.stringify({ program, ...result, memory }));
    assert.equal(result.done, `${program}:match`, `${program}: ${result.result}\n${result.stderr}`);
    if (program === 'cgdraw') {
      await page.waitForFunction(() => {
        const image = document.querySelector('#drawing');
        return image.complete && image.naturalWidth === 400 && image.naturalHeight === 300;
      });
      const image = await page.evaluate(async () => {
        const image = document.querySelector('#drawing');
        const response = await fetch(image.src);
        return { src: image.src, width: image.naturalWidth, height: image.naturalHeight,
          bytes: Array.from(new Uint8Array(await response.arrayBuffer())) };
      });
      assert.ok(image.src.startsWith('blob:'), 'cgdraw must display the guest PNG Blob');
      assert.equal(image.width, 400);
      assert.equal(image.height, 300);
      const reference = await page.request.get(new URL('/bin/cgdraw.a64sim.png', url).href);
      assert.ok(reference.ok(), `cgdraw reference: HTTP ${reference.status()}`);
      const png = Buffer.from(image.bytes);
      assert.deepEqual(png, await reference.body(), 'displayed cgdraw PNG differs from a64sim reference');
      const pngPath = process.env.A64WEB_PNG ?? '/tmp/a64web-cgdraw-browser.png';
      const screenshotPath = process.env.A64WEB_SCREENSHOT ?? '/tmp/a64web-cgdraw.png';
      await writeFile(pngPath, png);
      await page.screenshot({ path: screenshotPath, fullPage: true });
      console.log(JSON.stringify({ program, pngPath, screenshotPath, pngBytes: png.byteLength }));
    }
    if (program === 'simfb') {
      const frame = await page.evaluate(() => {
        const c = document.querySelector('#framebuffer');
        return { width: c.width, height: c.height, seq: c.dataset.seq,
          pixels: Array.from(c.getContext('2d').getImageData(0, 0, c.width, c.height).data), bgra: window.__guestBgra };
      });
      assert.equal(frame.width, 64); assert.equal(frame.height, 48); assert.ok(BigInt(frame.seq) > 0n);
      const response = await page.request.get(new URL('/bin/simfb.a64sim.bgra', url).href);
      assert.ok(response.ok());
      const reference = await response.body(), actual = Buffer.from(frame.bgra);
      assert.deepEqual(actual, reference, 'guest BGRA dump differs from a64sim');
      const stride = reference.readUInt32LE(8), rgba = Buffer.alloc(frame.width * frame.height * 4);
      for (let y = 0; y < frame.height; y++) for (let x = 0; x < frame.width; x++) {
        const s = 16 + y * stride + x * 4, d = (y * frame.width + x) * 4;
        rgba[d] = reference[s + 2]; rgba[d + 1] = reference[s + 1]; rgba[d + 2] = reference[s]; rgba[d + 3] = reference[s + 3];
      }
      assert.deepEqual(Buffer.from(frame.pixels), rgba, 'canvas pixels differ from presented BGRA');
      const bgraPath = process.env.A64WEB_BGRA ?? '/tmp/a64web-simfb-browser.bgra';
      const screenshotPath = process.env.A64WEB_SIMFB_SCREENSHOT ?? '/tmp/a64web-simfb.png';
      await writeFile(bgraPath, actual);
      await page.screenshot({ path: screenshotPath, fullPage: true });
      console.log(JSON.stringify({ program, bgraPath, screenshotPath, bytes: actual.length, seq: frame.seq }));
    }
  }
} finally {
  await browser.close();
}
