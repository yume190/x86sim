//! mtlgpu-bench: measured costs of the Metal-like layer on this machine's wgpu adapter (headless; the windowed
//! frame time is mtlgpu-demo's). Prints a markdown table.
//!   mtlgpu-bench [--iters N]

use mtlgpu::scene::{rss_kib, summarize, Triangle};
use mtlgpu::*;
use std::time::Instant;

const COLORS: [[f32; 4]; 3] = [[1.0, 0.1, 0.1, 1.0], [0.1, 1.0, 0.1, 1.0], [0.1, 0.1, 1.0, 1.0]];
const CLEAR: [f64; 4] = [0.05, 0.05, 0.1, 1.0];

/// per-iteration times in microseconds of `n` calls of `f`
fn sample(n: usize, mut f: impl FnMut()) -> Vec<f64> {
    (0..n)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed().as_secs_f64() * 1e6
        })
        .collect()
}

fn row(what: &str, unit: &str, mut v: Vec<f64>) {
    let s = summarize(&mut v);
    println!("| {what} | {} | {:.1} | {:.1} | {:.1} | {unit} |", s.n, s.p50, s.avg, s.p95);
}

/// commit + wait of an empty command buffer: the queue is idle afterwards (flushes queued writes)
fn flush(g: &mut Gpu, q: Handle) {
    let cb = g.cmdbuf_new(q).unwrap();
    g.cmdbuf_commit(cb).unwrap();
    g.cmdbuf_wait(cb).unwrap();
    g.release(Kind::CommandBuffer, cb).unwrap();
}

fn main() {
    let iters: usize = std::env::args()
        .skip_while(|a| a != "--iters")
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(500);
    let t_init = Instant::now();
    let mut g = Gpu::new_headless().expect("gpu init");
    let init_ms = t_init.elapsed().as_secs_f64() * 1e3;
    let rss0 = rss_kib().unwrap_or(0);
    println!("adapter: {} (device init {init_ms:.1} ms, RSS {:.1} MiB)\n", g.adapter_name(), rss0 as f64 / 1024.0);
    println!("| measurement | n | p50 | avg | p95 | unit |");
    println!("|---|---|---|---|---|---|");

    g.layer_set_drawable_size(512, 512).unwrap();
    let fmt = g.layer_pixel_format();
    let tri = Triangle::new(&mut g, fmt, COLORS, CLEAR).unwrap();
    for _ in 0..20 {
        tri.frame(&mut g).unwrap();  // warm-up: pipeline caches, staging
    }
    row("frame 512x512: nextDrawable, 1 draw, present, commit, wait", "us", sample(iters, || tri.frame(&mut g).unwrap()));
    row("submit+wait of an empty command buffer", "us", sample(iters, || flush(&mut g, tri.queue)));
    // CPU cost of encoding and committing one draw without waiting (the GPU runs behind)
    let target = g.texture_new(tri.device, fmt, 512, 512, USAGE_RENDER_TARGET).unwrap();
    let mut cbs = Vec::new();
    row("encode + commit 1 draw (no wait)", "us", sample(iters, || {
        let cb = tri.encode(&mut g, target).unwrap();
        g.cmdbuf_commit(cb).unwrap();
        cbs.push(cb);
    }));
    let last = *cbs.last().unwrap();
    g.cmdbuf_wait(last).unwrap();
    for cb in cbs {
        g.release(Kind::CommandBuffer, cb).unwrap();
    }

    let dev = tri.device;
    row("buffer_new 64 KiB (+ release)", "us", sample(200, || {
        let b = g.buffer_new(dev, 64 << 10, None).unwrap();
        g.release(Kind::Buffer, b).unwrap();
    }));
    row("texture_new 256x256 RGBA8 (+ release)", "us", sample(200, || {
        let t = g.texture_new(dev, PIXEL_RGBA8_UNORM, 256, 256, USAGE_SHADER_READ).unwrap();
        g.release(Kind::Texture, t).unwrap();
    }));
    row("library (WGSL) + render pipeline (+ release)", "us", sample(20, || {
        let l = g.library_new(dev, LibrarySource::Wgsl(mtlgpu::scene::TRIANGLE_WGSL)).unwrap();
        let p = g
            .pipeline_new(l, &PipelineDesc {
                vertex_function: "vs_main",
                fragment_function: "fs_main",
                color_format: fmt,
                vertex_layout: mtlgpu::scene::triangle_layout(),
                fragment_textures: 0,
            })
            .unwrap();
        g.release(Kind::Pipeline, p).unwrap();
        g.release(Kind::Library, l).unwrap();
    }));

    // CPU -> GPU: 4 MiB per iteration, timed until the GPU has it (write + empty submit + wait)
    const MB4: usize = 4 << 20;
    let data: Vec<u8> = (0..MB4).map(|i| (i * 31) as u8).collect();
    let b = g.buffer_new(dev, MB4 as u64, None).unwrap();
    let mut v = sample(20, || {
        g.buffer_write(b, 0, &data).unwrap();
        flush(&mut g, tri.queue);
    });
    let s = summarize(&mut v);
    println!("| buffer_write 4 MiB + flush | {} | {:.1} | {:.1} | {:.1} | us ({:.2} GB/s at p50) |", s.n, s.p50, s.avg, s.p95, MB4 as f64 / s.p50 / 1e3);
    assert_eq!(g.buffer_read(b, 12345, 4).unwrap(), data[12345..12349].to_vec(), "upload check");
    let t = g.texture_new(dev, PIXEL_RGBA8_UNORM, 1024, 1024, USAGE_SHADER_READ).unwrap();
    let r = Region { x: 0, y: 0, w: 1024, h: 1024 };
    let mut v = sample(20, || {
        g.texture_replace_region(t, r, 4096, &data).unwrap();
        flush(&mut g, tri.queue);
    });
    let s = summarize(&mut v);
    println!("| texture replaceRegion 1024x1024 RGBA8 (4 MiB) + flush | {} | {:.1} | {:.1} | {:.1} | us ({:.2} GB/s at p50) |", s.n, s.p50, s.avg, s.p95, MB4 as f64 / s.p50 / 1e3);
    let back = g.texture_get_bytes(t, Region { x: 0, y: 0, w: 4, h: 1 }, 16).unwrap();
    assert_eq!(back, data[..16].to_vec(), "texture upload check");
    let mut v = sample(20, || {
        let _ = g.buffer_read(b, 0, MB4).unwrap();
    });
    let s = summarize(&mut v);
    println!("| buffer_read 4 MiB (GPU -> CPU, staging map) | {} | {:.1} | {:.1} | {:.1} | us ({:.2} GB/s at p50) |", s.n, s.p50, s.avg, s.p95, MB4 as f64 / s.p50 / 1e3);
    g.release(Kind::Texture, t).unwrap();
    g.release(Kind::Buffer, b).unwrap();
    g.release(Kind::Texture, target).unwrap();
    let rss1 = rss_kib().unwrap_or(0);
    tri.release(&mut g);
    println!("\nRSS: {:.1} MiB after device init, {:.1} MiB at the end; live objects after release: {:?}", rss0 as f64 / 1024.0, rss1 as f64 / 1024.0, g.live_counts());
}
