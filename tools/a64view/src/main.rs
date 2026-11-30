mod input;
mod ring;

use input::{Event as InputEvent, Input};
use ring::{Frame, Ring};
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

struct Args {
    ring: PathBuf,
    scale: f64,
    command: Vec<OsString>,
}

fn args() -> Result<Option<Args>> {
    let mut argv = env::args_os().skip(1);
    let mut ring = env::temp_dir().join(format!("a64view-{}.ring", std::process::id()));
    let mut scale = 1.0;
    while let Some(arg) = argv.next() {
        match arg.to_str() {
            Some("--ring") => ring = argv.next().ok_or("--ring requires a path")?.into(),
            Some("--scale") => {
                scale = argv.next().ok_or("--scale requires a number")?.to_str()
                    .ok_or("invalid scale")?.parse::<f64>()?;
                if !scale.is_finite() || scale <= 0.0 {
                    return Err("--scale must be finite and positive".into());
                }
            }
            Some("--help" | "-h") => {
                println!("usage: a64view [--ring <path>] [--scale <factor>] -- <command> [args...]\n\
                    The child receives SIMFB_RING=<path> and paint input on stdin.\n\
                    Default ring: the OS temporary directory / a64view-<viewer-pid>.ring\n\
                    Scale is logical window points per frame point (default 1).\n\
                    Mouse: draw/select; text: type; Backspace: erase; Escape: clear.");
                return Ok(None);
            }
            Some("--") => {
                let command: Vec<_> = argv.collect();
                if command.is_empty() {
                    return Err("a command is required after --".into());
                }
                return Ok(Some(Args { ring, scale, command }));
            }
            _ => return Err(format!("unknown option {arg:?}; use --help").into()),
        }
    }
    Err("usage: a64view [--ring <path>] [--scale <factor>] -- <command> [args...]".into())
}

// Child::kill targets only the PID we spawned. Always reap it, including on GUI errors.
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[derive(Clone, Copy)]
struct Viewport {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Viewport {
    fn new(size: PhysicalSize<u32>, frame: &Frame) -> Self {
        let scale = (size.width as f64 / frame.width.max(1) as f64)
            .min(size.height as f64 / frame.height.max(1) as f64);
        let width = (frame.width as f64 * scale).round() as u32;
        let height = (frame.height as f64 * scale).round() as u32;
        Self { x: (size.width - width) / 2, y: (size.height - height) / 2, width, height }
    }

    fn point(self, pos: PhysicalPosition<f64>, frame: &Frame, dragging: bool) -> Option<(f64, f64)> {
        if self.width == 0 || self.height == 0 { return None; }
        let x = (pos.x - self.x as f64) * frame.width as f64 / self.width as f64;
        let y = (pos.y - self.y as f64) * frame.height as f64 / self.height as f64;
        if !dragging && (x < 0.0 || y < 0.0 || x >= frame.width as f64 || y >= frame.height as f64) {
            return None;
        }
        Some((x.clamp(0.0, frame.width as f64 - 0.001), y.clamp(0.0, frame.height as f64 - 0.001)))
    }
}

struct App {
    args: Args,
    child: ChildGuard,
    input: Input,
    probe: Option<input::Probe>,
    window: Option<Rc<Window>>,
    surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    ring: Option<Ring>,
    frame: Frame,
    cursor: Option<PhysicalPosition<f64>>,
    dragging: bool,
    composing: bool,
    sized: bool,
    next_poll: Instant,
    status: Option<ExitStatus>,
    error: Option<Box<dyn Error>>,
}

impl App {
    fn fail(&mut self, event_loop: &ActiveEventLoop, error: impl Into<Box<dyn Error>>) {
        self.error = Some(error.into());
        event_loop.exit();
    }

    fn send(&mut self, event_loop: &ActiveEventLoop, event: InputEvent<'_>) {
        if let Err(e) = self.input.send(event) {
            self.fail(event_loop, e);
        }
    }

    fn point(&self, dragging: bool) -> Option<(f64, f64)> {
        let size = self.window.as_ref()?.inner_size();
        Viewport::new(size, &self.frame).point(self.cursor?, &self.frame, dragging)
    }

    fn poll(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        if let Some(status) = self.child.0.try_wait()? {
            self.status = Some(status);
            event_loop.exit();
            return Ok(());
        }
        if self.ring.is_none() {
            self.ring = Ring::open(&self.args.ring)?;
        }
        if let Some(ring) = &mut self.ring {
            if ring.refresh(&self.args.ring)? { self.frame.seq = 0; }
            let old_size = (self.frame.width, self.frame.height);
            if ring.update(&mut self.frame)? {
                if let Some(window) = &self.window {
                    if !self.sized {
                        let _ = window.request_inner_size(LogicalSize::new(
                            self.frame.width as f64 * self.args.scale,
                            self.frame.height as f64 * self.args.scale,
                        ));
                        self.sized = true;
                    }
                    if old_size != (self.frame.width, self.frame.height) {
                        window.set_title(&format!("a64view — {}×{}", self.frame.width, self.frame.height));
                    }
                    window.request_redraw();
                }
            }
        }
        if let Some(probe) = &mut self.probe {
            if probe.poll(&mut self.input, self.frame.seq)? { event_loop.exit(); }
        }
        Ok(())
    }

    fn redraw(&mut self) -> Result<()> {
        let window = self.window.as_ref().ok_or("window unavailable")?;
        let size = window.inner_size();
        let (Some(width), Some(height)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        let surface = self.surface.as_mut().ok_or("surface unavailable")?;
        surface.resize(width, height)?;
        let mut buffer = surface.buffer_mut()?;
        let background = 0x00202020;
        let viewport = Viewport::new(size, &self.frame);
        if self.frame.seq != 0 && viewport.width > 0 && viewport.height > 0 {
            let row_width = size.width as usize;
            buffer[..viewport.y as usize * row_width].fill(background);
            buffer[(viewport.y + viewport.height) as usize * row_width..].fill(background);
            for y in 0..viewport.height as usize {
                let sy = y * self.frame.height as usize / viewport.height as usize;
                let dest = (y + viewport.y as usize) * size.width as usize + viewport.x as usize;
                let row = (y + viewport.y as usize) * row_width;
                buffer[row..dest].fill(background);
                buffer[dest + viewport.width as usize..row + row_width].fill(background);
                let source = sy * self.frame.width as usize;
                if viewport.width == self.frame.width {
                    buffer[dest..dest + viewport.width as usize]
                        .copy_from_slice(&self.frame.pixels[source..source + self.frame.width as usize]);
                    continue;
                }
                for x in 0..viewport.width as usize {
                    let sx = x * self.frame.width as usize / viewport.width as usize;
                    buffer[dest + x] = self.frame.pixels[source + sx];
                }
            }
        } else {
            buffer.fill(background);
        }
        window.pre_present_notify();
        buffer.present()?;
        Ok(())
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() { return; }
        let result = (|| -> Result<_> {
            let window = Rc::new(event_loop.create_window(Window::default_attributes()
                .with_title("a64view — waiting for frames")
                .with_inner_size(LogicalSize::new(480.0 * self.args.scale, 800.0 * self.args.scale)))?);
            window.set_ime_allowed(true);
            let context = softbuffer::Context::new(window.clone())?;
            let surface = softbuffer::Surface::new(&context, window.clone())?;
            Ok((window, surface))
        })();
        match result {
            Ok((window, surface)) => {
                self.window = Some(window);
                self.surface = Some(surface);
            }
            Err(e) => self.fail(event_loop, e),
        }
    }

    fn suspended(&mut self, _: &ActiveEventLoop) {
        self.surface = None;
        self.window = None;
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        // Probe mode isolates integration measurements from the live desktop.
        if self.probe.is_some() && matches!(&event,
            WindowEvent::CursorMoved { .. } | WindowEvent::CursorLeft { .. }
            | WindowEvent::MouseInput { .. } | WindowEvent::KeyboardInput { .. }
            | WindowEvent::Ime(_) | WindowEvent::Focused(_)) { return; }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(window) = &self.window { window.request_redraw(); }
            }
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.redraw() { self.fail(event_loop, e); }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = Some(position);
                if self.dragging {
                    if let Some((x, y)) = self.point(true) { self.send(event_loop, InputEvent::Move(x, y)); }
                }
            }
            WindowEvent::CursorLeft { .. } => self.cursor = None,
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                if state == ElementState::Pressed {
                    if let Some((x, y)) = self.point(false) {
                        self.dragging = true;
                        self.send(event_loop, InputEvent::Down(x, y));
                    }
                } else if self.dragging {
                    self.dragging = false;
                    self.send(event_loop, InputEvent::Up);
                }
            }
            WindowEvent::Focused(false) => {
                self.cursor = None;
                self.composing = false;
                if self.dragging {
                    self.dragging = false;
                    self.send(event_loop, InputEvent::Up);
                }
            }
            WindowEvent::Ime(Ime::Preedit(text, _)) => self.composing = !text.is_empty(),
            WindowEvent::Ime(Ime::Commit(text)) => {
                self.composing = false;
                self.send(event_loop, InputEvent::Text(&text));
            }
            WindowEvent::Ime(Ime::Disabled) => self.composing = false,
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. }
                if event.state == ElementState::Pressed && !self.composing => {
                match event.logical_key {
                    Key::Named(NamedKey::Backspace) => self.send(event_loop, InputEvent::Backspace),
                    Key::Named(NamedKey::Escape) => self.send(event_loop, InputEvent::Clear),
                    _ => {
                        if let Some(text) = event.text { self.send(event_loop, InputEvent::Text(&text)); }
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if now >= self.next_poll {
            if let Err(e) = self.poll(event_loop) { self.fail(event_loop, e); }
            let hz = self.window.as_ref().and_then(|w| w.current_monitor())
                .and_then(|m| m.refresh_rate_millihertz()).unwrap_or(60_000).clamp(30_000, 240_000);
            self.next_poll = Instant::now() + Duration::from_secs_f64(1000.0 / hz as f64);
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_poll));
    }
}

fn run() -> Result<i32> {
    let Some(args) = args()? else { return Ok(0); };
    let event_loop = EventLoop::new()?;
    let mut child = ChildGuard(Command::new(&args.command[0]).args(&args.command[1..])
        .env("SIMFB_RING", &args.ring).stdin(Stdio::piped()).spawn()?);
    let input = Input::new(child.0.stdin.take().ok_or("child stdin unavailable")?);
    eprintln!("a64view: child PID {}, ring {}", child.0.id(), args.ring.display());
    let mut app = App {
        args, child, input, window: None, surface: None, ring: None,
        probe: input::Probe::from_env(),
        frame: Frame::default(), cursor: None, dragging: false, composing: false, sized: false,
        next_poll: Instant::now(), status: None, error: None,
    };
    event_loop.run_app(&mut app)?;
    if let Some(error) = app.error.take() { return Err(error); }
    Ok(app.status.map(|s| s.code().unwrap_or(1)).unwrap_or(0))
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => { eprintln!("a64view: {e}"); std::process::exit(1); }
    }
}
