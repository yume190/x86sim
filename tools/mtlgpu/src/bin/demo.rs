//! mtlgpu-demo: presents a triangle every frame through the Metal-like API.
//!   mtlgpu-demo [--frames N] [--headless] [--no-vsync] [--abi-table]

use mtlgpu::scene::{rss_kib, summarize, Triangle};
use mtlgpu::*;
use std::sync::Arc;
use std::time::Instant;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

const COLORS: [[f32; 4]; 3] = [[1.0, 0.1, 0.1, 1.0], [0.1, 1.0, 0.1, 1.0], [0.1, 0.1, 1.0, 1.0]];
const CLEAR: [f64; 4] = [0.05, 0.05, 0.1, 1.0];

struct Args {
    frames: u32,
    headless: bool,
    vsync: bool,
}

fn report(mode: &str, gpu: &Gpu, frame_ms: &mut Vec<f64>, wall: f64) {
    let n = frame_ms.len();
    let s = summarize(frame_ms);
    println!("mode: {mode}");
    println!("adapter: {}", gpu.adapter_name());
    println!("layer: {:?} pixel_format={} window_surface={}", gpu.layer_size(), gpu.layer_pixel_format(), gpu.layer_has_surface());
    println!("frames rendered: {n}, presented: {}", gpu.frames_presented);
    println!(
        "frame time ms: min {:.3} avg {:.3} p50 {:.3} p95 {:.3} max {:.3}",
        s.min, s.avg, s.p50, s.p95, s.max
    );
    println!("wall {wall:.3}s => {:.1} fps (average)", n as f64 / wall);
    if let Some(r) = rss_kib() {
        println!("rss: {:.1} MiB", r as f64 / 1024.0);
    }
}

fn run_headless(a: &Args) {
    let mut gpu = Gpu::new_headless().expect("gpu init");
    gpu.layer_set_drawable_size(512, 512).unwrap();
    let fmt = gpu.layer_pixel_format();
    let tri = Triangle::new(&mut gpu, fmt, COLORS, CLEAR).unwrap();
    let mut ms = Vec::new();
    let t0 = Instant::now();
    for _ in 0..a.frames {
        let t = Instant::now();
        tri.frame(&mut gpu).expect("frame");
        ms.push(t.elapsed().as_secs_f64() * 1e3);
    }
    let wall = t0.elapsed().as_secs_f64();
    report("headless (offscreen drawable)", &gpu, &mut ms, wall);
    tri.release(&mut gpu);
    println!("live objects after release: {:?}", gpu.live_counts());
}

struct App {
    args: Args,
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    tri: Option<Triangle>,
    ms: Vec<f64>,
    start: Instant,
    skipped: u32,
}

impl App {
    fn finish(&mut self, el: &ActiveEventLoop) {
        if let (Some(mut gpu), Some(tri)) = (self.gpu.take(), self.tri.take()) {
            let wall = self.start.elapsed().as_secs_f64();
            report(if self.args.vsync { "window (vsync)" } else { "window (no vsync)" }, &gpu, &mut self.ms, wall);
            println!("occluded/skipped frames: {}", self.skipped);
            tri.release(&mut gpu);
            println!("live objects after release: {:?}", gpu.live_counts());
        }
        el.exit();
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let w = Arc::new(
            el.create_window(Window::default_attributes().with_title("mtlgpu demo").with_inner_size(LogicalSize::new(512, 512)))
                .expect("window"),
        );
        let size = w.inner_size();
        let mut gpu = match Gpu::new(GpuOptions {
            surface: Some((w.clone().into(), size.width, size.height)),
            vsync: self.args.vsync,
            ..Default::default()
        }) {
            Ok(g) => g,
            Err((m, _)) => {
                eprintln!("gpu init failed: {m}");
                el.exit();
                return;
            }
        };
        let fmt = gpu.layer_pixel_format();
        let tri = Triangle::new(&mut gpu, fmt, COLORS, CLEAR).unwrap();
        self.window = Some(w);
        self.gpu = Some(gpu);
        self.tri = Some(tri);
        self.start = Instant::now();
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _id: WindowId, ev: WindowEvent) {
        match ev {
            WindowEvent::CloseRequested => self.finish(el),
            WindowEvent::Resized(s) if s.width > 0 && s.height > 0 => {
                if let Some(g) = &mut self.gpu {
                    let _ = g.layer_set_drawable_size(s.width, s.height);
                }
            }
            WindowEvent::RedrawRequested => {
                let (Some(gpu), Some(tri)) = (&mut self.gpu, &self.tri) else { return };
                let t = Instant::now();
                match tri.frame(gpu) {
                    Ok(()) => self.ms.push(t.elapsed().as_secs_f64() * 1e3),
                    Err(Error::State) => self.skipped += 1,
                    Err(e) => {
                        eprintln!("frame failed: {e:?}: {}", gpu.last_error());
                        self.finish(el);
                        return;
                    }
                }
                if self.ms.len() as u32 >= self.args.frames || self.start.elapsed().as_secs() > 60 {
                    self.finish(el);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _el: &ActiveEventLoop) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }
}

fn main() {
    let mut args = Args { frames: 120, headless: false, vsync: true };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--frames" => args.frames = it.next().and_then(|v| v.parse().ok()).expect("--frames N"),
            "--headless" => args.headless = true,
            "--no-vsync" => args.vsync = false,
            "--abi-table" => {
                println!("| id | name | args (x0..) | result |\n|---|---|---|---|");
                for (n, id, a, r) in hostcall::TABLE {
                    println!("| `{id:#06x}` | `{n}` | {a} | {r} |");
                }
                return;
            }
            other => {
                eprintln!("unknown argument {other}\nusage: mtlgpu-demo [--frames N] [--headless] [--no-vsync] [--abi-table]");
                std::process::exit(2);
            }
        }
    }
    if args.headless {
        run_headless(&args);
        return;
    }
    let el = EventLoop::new().expect("event loop");
    el.set_control_flow(ControlFlow::Poll);
    let mut app = App { args, window: None, gpu: None, tri: None, ms: Vec::new(), start: Instant::now(), skipped: 0 };
    el.run_app(&mut app).expect("run");
}
