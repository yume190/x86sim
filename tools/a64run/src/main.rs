//! a64run: runs a module made by a64wasm (an arm64 Mach-O translated to WebAssembly) in wasmtime with WASI preview 1
//! and the host interface `a64.hostcall`: the guest's `svc #0x100` with the function id in x16 and arguments in
//! x0..x7 reaches mtlgpu (the Metal-like layer over wgpu), and the result goes back to x0. Guest pointers are
//! translated through the module's guest window (its exported globals) and bounds-checked; no native pointer is ever
//! given to the guest.
//!
//!   a64run [--interp a64interp.wasm] [--png out.png] [--window] <module.wasm> [guest args...]
//!
//! --interp: the interpreter module of --mode hybrid / interp (instantiated first, its memory shared).
//! --png:    after the guest exits, the offscreen drawable's last frame is written as a PNG.
//! --window: the guest runs on a winit window's surface (its frames are presented there) instead of offscreen.

// wasmtime 51 has its own error type (anyhow-compatible API); one error type for the whole runner
use wasmtime::error::Context;
use wasmtime::{bail, format_err as anyhow, Result};
use mtlgpu::hostcall::{self, Fault, GuestMemory};
use mtlgpu::{Gpu, GpuOptions, Kind, Region};
use wasmtime::{Caller, Config, Engine, Extern, Linker, Module, Store};
use wasmtime_wasi::p1::WasiP1Ctx;
use wasmtime_wasi::{I32Exit, WasiCtxBuilder};

// CpuState layout (tools/a64wasm/src/abi.h)
const K_X: usize = 0;

struct Host {
    wasi: WasiP1Ctx,
    gpu: Option<Gpu>, // made on the first host call (headless) unless given (window)
    window: Option<(u64, u64, u64)>, // guest window lo, size, linear base
    hostcalls: u64,
}

/// The guest's view of linear memory: guest address g (top byte ignored) at g - lo + base, inside [lo, lo + size).
struct Window<'a> {
    mem: &'a mut [u8],
    lo: u64,
    size: u64,
    base: u64,
}
impl Window<'_> {
    fn range(&self, addr: u64, len: usize) -> Option<std::ops::Range<usize>> {
        let g = (addr & 0x00ff_ffff_ffff_ffff).checked_sub(self.lo)?;
        if g.checked_add(len as u64)? > self.size {
            return None;
        }
        let start = (self.base + g) as usize;
        let end = start.checked_add(len)?;
        (end <= self.mem.len()).then_some(start..end)
    }
}
impl GuestMemory for Window<'_> {
    fn read(&self, addr: u64, len: usize) -> std::result::Result<Vec<u8>, Fault> {
        let r = self.range(addr, len).ok_or(Fault { addr, len })?;
        Ok(self.mem[r].to_vec())
    }
    fn write(&mut self, addr: u64, bytes: &[u8]) -> std::result::Result<(), Fault> {
        let r = self.range(addr, bytes.len()).ok_or(Fault { addr, len: bytes.len() })?;
        self.mem[r].copy_from_slice(bytes);
        Ok(())
    }
}

fn hostcall_import(mut caller: Caller<'_, Host>, func: i32, state: i32) -> Result<()> {
    let Some(Extern::Memory(memory)) = caller.get_export("memory") else { bail!("module exports no memory") };
    let window = match caller.data().window {
        Some(w) => w,
        None => {
            let g = |c: &mut Caller<'_, Host>, n: &str| -> Result<u64> {
                let Some(Extern::Global(gl)) = c.get_export(n) else { bail!("module exports no {n}") };
                let v = gl.get(&mut *c);
                v.i64().map(|x| x as u64).or(v.i32().map(|x| x as u32 as u64)).ok_or_else(|| anyhow!("{n}: wrong type"))
            };
            let w = (g(&mut caller, "a64_window_lo")?, g(&mut caller, "a64_window_size")?, g(&mut caller, "a64_guest_base")?);
            caller.data_mut().window = Some(w);
            w
        }
    };
    let (mem, host) = memory.data_and_store_mut(&mut caller);
    if host.gpu.is_none() {
        host.gpu = Some(Gpu::new_headless().map_err(|e| anyhow!("gpu init: {e:?}"))?);
    }
    let st = state as u32 as usize;
    let regs = mem.get(st + K_X..st + K_X + 64).ok_or_else(|| anyhow!("CpuState outside memory"))?;
    let mut args = [0u64; 8];
    for (i, a) in args.iter_mut().enumerate() {
        *a = u64::from_le_bytes(regs[8 * i..8 * i + 8].try_into().unwrap());
    }
    let mut w = Window { mem, lo: window.0, size: window.1, base: window.2 };
    let gpu = host.gpu.as_mut().unwrap();
    let mut r = hostcall::hostcall(gpu, func as u32, args, &mut w);
    // CAMetalLayer.nextDrawable blocks up to 1 s for a drawable; wgpu's Metal backend instead reports the window
    // occluded (E_STATE) until macOS marks it visible, which a guest's frame loop outruns. Wait like Metal does.
    let t0 = std::time::Instant::now();
    while func as u32 == hostcall::f::LAYER_NEXT_DRAWABLE && r == mtlgpu::Error::State.code() && t0.elapsed().as_millis() < 1000 {
        std::thread::sleep(std::time::Duration::from_millis(2));
        r = hostcall::hostcall(gpu, func as u32, args, &mut w);
    }
    if r < 0 && std::env::var_os("A64RUN_TRACE").is_some() {
        eprintln!("a64run: host call {func:#x} -> {r}: {}", gpu.last_error());
    }
    w.mem[st + K_X..st + K_X + 8].copy_from_slice(&r.to_le_bytes());
    host.hostcalls += 1;
    Ok(())
}

#[derive(Clone)]
struct Args {
    interp: Option<String>,
    png: Option<String>,
    window: bool,
    module: String,
    guest: Vec<String>,
}

fn parse_args() -> Result<Args> {
    let mut a = Args { interp: None, png: None, window: false, module: String::new(), guest: Vec::new() };
    let mut it = std::env::args().skip(1);
    while let Some(s) = it.next() {
        match s.as_str() {
            "--interp" if a.module.is_empty() => a.interp = Some(it.next().context("--interp <file>")?),
            "--png" if a.module.is_empty() => a.png = Some(it.next().context("--png <file>")?),
            "--window" if a.module.is_empty() => a.window = true,
            _ if a.module.is_empty() => a.module = s,
            _ => a.guest.push(s),
        }
    }
    if a.module.is_empty() {
        bail!("usage: a64run [--interp a64interp.wasm] [--png out.png] [--window] <module.wasm> [guest args...]");
    }
    Ok(a)
}

/// Runs the guest to completion; returns its exit status and the store (the GPU state stays for --png).
fn run(a: &Args, gpu: Option<Gpu>) -> Result<(i32, Store<Host>)> {
    let mut cfg = Config::new();
    cfg.wasm_tail_call(true).wasm_simd(true);
    let engine = Engine::new(&cfg)?;
    let mut argv = vec![a.module.clone()];
    argv.extend(a.guest.iter().cloned());
    let wasi = WasiCtxBuilder::new().inherit_stdio().args(&argv).build_p1();
    let mut store = Store::new(&engine, Host { wasi, gpu, window: None, hostcalls: 0 });
    let mut linker: Linker<Host> = Linker::new(&engine);
    wasmtime_wasi::p1::add_to_linker_sync(&mut linker, |h| &mut h.wasi)?;
    linker.func_wrap("a64", "hostcall", hostcall_import)?;
    if let Some(p) = &a.interp {
        let m = Module::from_file(&engine, p).with_context(|| format!("loading {p}"))?;
        let inst = linker.instantiate(&mut store, &m)?;
        linker.instance(&mut store, "a64interp", inst)?;
    }
    let module = Module::from_file(&engine, &a.module).with_context(|| format!("loading {}", a.module))?;
    let inst = linker.instantiate(&mut store, &module)?;
    let start = inst.get_typed_func::<(), ()>(&mut store, "_start")?;
    let status = match start.call(&mut store, ()) {
        Ok(()) => 0,
        Err(e) => match e.downcast_ref::<I32Exit>() {
            Some(x) => x.0,
            None => return Err(e),
        },
    };
    Ok((status, store))
}

fn save_png(store: &mut Store<Host>, path: &str) -> Result<()> {
    let g = store.data_mut().gpu.as_mut().ok_or_else(|| anyhow!("--png: the guest made no GPU calls"))?;
    let (w, h) = g.layer_size();
    let pixel = g.layer_pixel_format();
    let d = g.layer_next_drawable().map_err(|e| anyhow!("drawable: {e:?}"))?;
    let t = g.drawable_texture(d).map_err(|e| anyhow!("drawable texture: {e:?}"))?;
    let bytes = g.texture_get_bytes(t, Region { x: 0, y: 0, w, h }, w * 4).map_err(|e| anyhow!("read back: {e:?}"))?;
    let _ = g.release(Kind::Texture, t);
    let _ = g.release(Kind::Drawable, d);
    mtlgpu::write_png(std::path::Path::new(path), w, h, &mtlgpu::scene::to_rgba(pixel, &bytes))?;
    eprintln!("a64run: wrote {path} ({w}x{h})");
    Ok(())
}

fn finish(status: i32, store: &Store<Host>) -> ! {
    let h = store.data();
    if std::env::var_os("A64RUN_STATS").is_some() {
        eprintln!("a64run: exit {status}, {} host calls, live GPU objects {:?}", h.hostcalls, h.gpu.as_ref().map(|g| g.live_counts()));
    }
    std::process::exit(status)
}

mod window {
    use super::*;
    use std::sync::Arc;
    use winit::application::ApplicationHandler;
    use winit::dpi::LogicalSize;
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
    use winit::window::{Window, WindowId};

    struct App {
        args: Args,
        window: Option<Arc<Window>>,
        gpu: Option<Gpu>, // made in resumed, moved to the guest thread at the first redraw
        guest: Option<std::thread::JoinHandle<Result<(i32, Store<Host>)>>>,
        result: Option<Result<(i32, Store<Host>)>>,
    }
    impl ApplicationHandler for App {
        // The window and its surface are made on the event loop thread. The guest starts at the window's first
        // redraw (the window is on screen: before that every nextDrawable reports it occluded) on its own thread,
        // with the GPU state moved there, while this thread keeps pumping window events.
        fn resumed(&mut self, el: &ActiveEventLoop) {
            if self.window.is_some() {
                return;
            }
            let w = Arc::new(
                el.create_window(Window::default_attributes().with_title("a64run").with_inner_size(LogicalSize::new(512, 512)))
                    .expect("window"),
            );
            let size = w.inner_size();
            let opts = GpuOptions { surface: Some((w.clone().into(), size.width, size.height)), ..Default::default() };
            match Gpu::new(opts) {
                Ok(g) => self.gpu = Some(g),
                Err((m, _)) => {
                    self.result = Some(Err(anyhow!("gpu init: {m}")));
                    el.exit();
                    return;
                }
            }
            w.request_redraw();
            self.window = Some(w);
        }
        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, ev: WindowEvent) {
            if !matches!(ev, WindowEvent::RedrawRequested) {
                return;
            }
            if let Some(gpu) = self.gpu.take() {
                let args = self.args.clone();
                self.guest = Some(std::thread::spawn(move || run(&args, Some(gpu))));
            }
        }
        fn about_to_wait(&mut self, el: &ActiveEventLoop) {
            if self.guest.as_ref().is_some_and(|g| g.is_finished()) {
                let r = self.guest.take().unwrap().join();
                self.result = Some(r.unwrap_or_else(|_| Err(anyhow!("the guest thread panicked"))));
                el.exit();
            }
        }
    }

    pub fn run_in_window(a: &Args) -> Result<(i32, Store<Host>)> {
        let el = EventLoop::new()?;
        el.set_control_flow(ControlFlow::Poll);
        let mut app = App { args: a.clone(), window: None, gpu: None, guest: None, result: None };
        el.run_app(&mut app)?;
        app.result.unwrap_or_else(|| Err(anyhow!("the event loop ended before the window opened")))
    }
}

fn main() -> Result<()> {
    let a = parse_args()?;
    let (status, mut store) = if a.window { window::run_in_window(&a)? } else { run(&a, None)? };
    if let Some(p) = &a.png {
        if a.window {
            eprintln!("a64run: --png reads the offscreen drawable; with --window the frames went to the window");
        } else {
            save_png(&mut store, p)?;
        }
    }
    finish(status, &store)
}
