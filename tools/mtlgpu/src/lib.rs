//! mtlgpu: a minimal Metal-like API over wgpu.
//!
//! * Every object is an opaque `u32` handle (0 = invalid) living in a per-type table inside [`Gpu`].
//!   The top 4 bits of a handle carry the object kind, so passing a texture handle where a buffer is
//!   expected is detected instead of aliasing another object.
//! * Lifetimes are explicit: every `*_new` has a matching [`Gpu::release`]. wgpu objects referenced by
//!   a recorded command buffer are retained by the command buffer itself (like Metal), so releasing a
//!   buffer after encoding a draw that uses it is safe.
//! * Nothing here panics on bad guest input; every failure is an [`Error`] code plus a
//!   human-readable string in [`Gpu::last_error`].
//! * No native pointer ever leaves this crate: the guest-facing surface is [`hostcall`].
//!
//! Synchronisation mapping (see README): `commit` = `Queue::submit`, `waitUntilCompleted` =
//! `Device::poll(Wait{submission_index})`, `status` = `poll(Poll)` + `on_submitted_work_done` flag,
//! `presentDrawable` = `Queue::present` after the submit of the same command buffer.

pub mod hostcall;
pub mod scene;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub type Handle = u32;

/// Error codes. Hostcall returns `-(code)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Error {
    InvalidHandle = 1,
    InvalidArg = 2,
    Unsupported = 3,
    /// Guest memory access failed.
    Fault = 4,
    /// wgpu validation/OOM/compile failure; details in `last_error`.
    Gpu = 5,
    /// API used in the wrong state (e.g. encoder after commit).
    State = 6,
    NoFunction = 7,
}
impl Error {
    pub fn code(self) -> i64 {
        -(self as i64)
    }
}
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Object kinds; also the handle tag (bits 28..31) and the `RELEASE` kind argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Kind {
    Device = 1,
    Queue = 2,
    Buffer = 3,
    Texture = 4,
    Library = 5,
    Pipeline = 6,
    CommandBuffer = 7,
    Encoder = 8,
    Drawable = 9,
}
impl Kind {
    pub fn from_u32(v: u32) -> Option<Kind> {
        Some(match v {
            1 => Kind::Device,
            2 => Kind::Queue,
            3 => Kind::Buffer,
            4 => Kind::Texture,
            5 => Kind::Library,
            6 => Kind::Pipeline,
            7 => Kind::CommandBuffer,
            8 => Kind::Encoder,
            9 => Kind::Drawable,
            _ => return None,
        })
    }
}

/// Handle table. Slots are never reused, so a released handle stays invalid forever (no ABA).
struct Table<T> {
    kind: Kind,
    slots: Vec<Option<T>>,
}
const INDEX_MASK: u32 = (1 << 28) - 1;
impl<T> Table<T> {
    fn new(kind: Kind) -> Self {
        Table { kind, slots: Vec::new() }
    }
    fn insert(&mut self, v: T) -> Result<Handle> {
        if self.slots.len() as u32 >= INDEX_MASK {
            return Err(Error::State);
        }
        self.slots.push(Some(v));
        Ok(((self.kind as u32) << 28) | self.slots.len() as u32)
    }
    fn idx(&self, h: Handle) -> Option<usize> {
        if h >> 28 != self.kind as u32 {
            return None;
        }
        let i = (h & INDEX_MASK) as usize;
        if i == 0 || i > self.slots.len() {
            None
        } else {
            Some(i - 1)
        }
    }
    fn get(&self, h: Handle) -> Option<&T> {
        self.idx(h).and_then(|i| self.slots[i].as_ref())
    }
    fn get_mut(&mut self, h: Handle) -> Option<&mut T> {
        self.idx(h).and_then(move |i| self.slots[i].as_mut())
    }
    fn remove(&mut self, h: Handle) -> Option<T> {
        self.idx(h).and_then(|i| self.slots[i].take())
    }
    fn live(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }
}

// ---- Metal enum values (ABI) -------------------------------------------------------------------

pub const PIXEL_RGBA8_UNORM: u32 = 70;
pub const PIXEL_RGBA8_UNORM_SRGB: u32 = 71;
pub const PIXEL_BGRA8_UNORM: u32 = 80;
pub const PIXEL_BGRA8_UNORM_SRGB: u32 = 81;

pub const USAGE_SHADER_READ: u32 = 1;
pub const USAGE_SHADER_WRITE: u32 = 2;
pub const USAGE_RENDER_TARGET: u32 = 4;

pub const LOAD_DONT_CARE: u32 = 0;
pub const LOAD_LOAD: u32 = 1;
pub const LOAD_CLEAR: u32 = 2;

pub const PRIM_POINT: u32 = 0;
pub const PRIM_LINE: u32 = 1;
pub const PRIM_LINE_STRIP: u32 = 2;
pub const PRIM_TRIANGLE: u32 = 3;
pub const PRIM_TRIANGLE_STRIP: u32 = 4;

pub const VFMT_UCHAR4_NORMALIZED: u32 = 9;
pub const VFMT_FLOAT: u32 = 28;
pub const VFMT_FLOAT2: u32 = 29;
pub const VFMT_FLOAT3: u32 = 30;
pub const VFMT_FLOAT4: u32 = 31;
pub const VFMT_UINT: u32 = 36;

/// MTLCommandBufferStatus subset.
pub const STATUS_NOT_ENQUEUED: i64 = 0;
pub const STATUS_COMMITTED: i64 = 2;
pub const STATUS_COMPLETED: i64 = 4;

fn pixel_to_wgpu(p: u32) -> Option<wgpu::TextureFormat> {
    use wgpu::TextureFormat as F;
    Some(match p {
        PIXEL_RGBA8_UNORM => F::Rgba8Unorm,
        PIXEL_RGBA8_UNORM_SRGB => F::Rgba8UnormSrgb,
        PIXEL_BGRA8_UNORM => F::Bgra8Unorm,
        PIXEL_BGRA8_UNORM_SRGB => F::Bgra8UnormSrgb,
        _ => return None,
    })
}
fn wgpu_to_pixel(f: wgpu::TextureFormat) -> u32 {
    use wgpu::TextureFormat as F;
    match f {
        F::Rgba8Unorm => PIXEL_RGBA8_UNORM,
        F::Rgba8UnormSrgb => PIXEL_RGBA8_UNORM_SRGB,
        F::Bgra8Unorm => PIXEL_BGRA8_UNORM,
        F::Bgra8UnormSrgb => PIXEL_BGRA8_UNORM_SRGB,
        _ => 0,
    }
}
fn vfmt_to_wgpu(f: u32) -> Option<wgpu::VertexFormat> {
    use wgpu::VertexFormat as V;
    Some(match f {
        VFMT_UCHAR4_NORMALIZED => V::Unorm8x4,
        VFMT_FLOAT => V::Float32,
        VFMT_FLOAT2 => V::Float32x2,
        VFMT_FLOAT3 => V::Float32x3,
        VFMT_FLOAT4 => V::Float32x4,
        VFMT_UINT => V::Uint32,
        _ => return None,
    })
}
fn prim_to_wgpu(p: u32) -> Option<wgpu::PrimitiveTopology> {
    use wgpu::PrimitiveTopology as T;
    Some(match p {
        PRIM_POINT => T::PointList,
        PRIM_LINE => T::LineList,
        PRIM_LINE_STRIP => T::LineStrip,
        PRIM_TRIANGLE => T::TriangleList,
        PRIM_TRIANGLE_STRIP => T::TriangleStrip,
        _ => return None,
    })
}

// ---- public descriptors ------------------------------------------------------------------------

/// Where a library's code comes from. Only WGSL is accepted today; the other variants exist so a
/// future MSL/metallib -> WGSL translator can plug in without changing callers.
#[derive(Debug, Clone)]
pub enum LibrarySource<'a> {
    Wgsl(&'a str),
    /// Metal Shading Language text (not yet translated: returns `Unsupported`).
    Msl(&'a str),
    /// Compiled `.metallib` bytes (not yet translated: returns `Unsupported`).
    MetalLib(&'a [u8]),
}

#[derive(Debug, Clone, PartialEq)]
pub struct VertexAttr {
    /// MTLVertexFormat value (see `VFMT_*`).
    pub format: u32,
    pub offset: u32,
    /// WGSL `@location(n)`.
    pub location: u32,
}
#[derive(Debug, Clone, PartialEq)]
pub struct VertexBuffer {
    pub stride: u32,
    pub per_instance: bool,
    pub attrs: Vec<VertexAttr>,
}
/// `buffers[i]` is fed by `setVertexBuffer(.., index = i)`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VertexLayout {
    pub buffers: Vec<VertexBuffer>,
}

pub struct PipelineDesc<'a> {
    pub vertex_function: &'a str,
    pub fragment_function: &'a str,
    /// MTLPixelFormat of color attachment 0.
    pub color_format: u32,
    pub vertex_layout: VertexLayout,
    /// Number of fragment textures (bindings 0..n at @group(0)); a nearest-clamp sampler is bound at
    /// @binding(n). 0 = no bind group.
    pub fragment_textures: u32,
}

pub struct RenderPassDesc {
    pub color_texture: Handle,
    pub load_action: u32,
    pub clear_color: [f64; 4],
}

#[derive(Debug, Clone, Copy)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

pub struct GpuOptions {
    pub backends: wgpu::Backends,
    /// Window surface (+ initial size). `None` = headless; the layer then renders offscreen.
    pub surface: Option<(wgpu::SurfaceTarget<'static>, u32, u32)>,
    pub vsync: bool,
}
impl Default for GpuOptions {
    fn default() -> Self {
        GpuOptions { backends: wgpu::Backends::PRIMARY, surface: None, vsync: true }
    }
}

// ---- internal objects --------------------------------------------------------------------------

struct Buf {
    buf: wgpu::Buffer,
    len: u64,
    /// CPU shadow, only used to turn unaligned writes into 4-byte aligned queue writes.
    shadow: Vec<u8>,
}
struct Tex {
    tex: wgpu::Texture,
    w: u32,
    h: u32,
    pixel: u32,
    /// COPY_SRC available (false for window surface textures).
    readable: bool,
}
struct Lib {
    module: wgpu::ShaderModule,
}
struct PipeInner {
    module: wgpu::ShaderModule,
    vfn: String,
    ffn: String,
    format: wgpu::TextureFormat,
    layout: VertexLayout,
    frag_tex: u32,
    pl: wgpu::PipelineLayout,
    bgl: Option<wgpu::BindGroupLayout>,
    variants: Mutex<HashMap<u32, wgpu::RenderPipeline>>,
}
type Pipe = Arc<PipeInner>;

enum Cmd {
    Pipeline(wgpu::RenderPipeline),
    VBuf(u32, wgpu::Buffer, u64),
    BindGroup(wgpu::BindGroup),
    Viewport([f32; 6]),
    Draw { start: u32, count: u32, instances: u32 },
}
struct Pass {
    view: wgpu::TextureView,
    load: u32,
    clear: [f64; 4],
    cmds: Vec<Cmd>,
}
struct CurPipe {
    pipe: Pipe,
}
struct Enc {
    cb: Handle,
    view: wgpu::TextureView,
    load: u32,
    clear: [f64; 4],
    cmds: Vec<Cmd>,
    cur: Option<CurPipe>,
    vbufs: HashMap<u32, ()>,
    ftex: HashMap<u32, wgpu::TextureView>,
}
#[derive(PartialEq, Clone, Copy)]
enum CbState {
    Recording,
    Committed,
}
struct Cb {
    state: CbState,
    open_encoder: bool,
    passes: Vec<Pass>,
    present: Vec<Handle>,
    submission: Option<wgpu::SubmissionIndex>,
    done: Arc<AtomicBool>,
}
struct Drawable {
    tex: wgpu::Texture,
    surf: Option<wgpu::SurfaceTexture>,
    w: u32,
    h: u32,
    pixel: u32,
    readable: bool,
}
struct Layer {
    surface: Option<(wgpu::Surface<'static>, wgpu::SurfaceConfiguration)>,
    w: u32,
    h: u32,
    pixel: u32,
    offscreen: Option<wgpu::Texture>,
}

/// Live object counts, for leak checks in tests/bench.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct LiveCounts {
    pub devices: usize,
    pub queues: usize,
    pub buffers: usize,
    pub textures: usize,
    pub libraries: usize,
    pub pipelines: usize,
    pub command_buffers: usize,
    pub encoders: usize,
    pub drawables: usize,
}

pub struct Gpu {
    #[allow(dead_code)]
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    sampler: wgpu::Sampler,
    layer: Layer,
    async_errors: Arc<Mutex<Vec<String>>>,
    last_error: String,
    pub frames_presented: u64,

    devices: Table<()>,
    queues: Table<()>,
    buffers: Table<Buf>,
    textures: Table<Tex>,
    libraries: Table<Lib>,
    pipelines: Table<Pipe>,
    cbs: Table<Cb>,
    encoders: Table<Enc>,
    drawables: Table<Drawable>,
}

fn align_up(v: u32, a: u32) -> u32 {
    v.div_ceil(a) * a
}

impl Gpu {
    pub fn new_headless() -> Result<Gpu> {
        Gpu::new(GpuOptions::default()).map_err(|e| e.1)
    }

    /// Create instance/adapter/device. On failure returns the message too (there is no `Gpu` yet to
    /// hold `last_error`).
    pub fn new(opts: GpuOptions) -> std::result::Result<Gpu, (String, Error)> {
        let fail = |m: String| (m, Error::Gpu);
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: opts.backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let mut surface = None;
        let (mut w, mut h) = (256, 256);
        if let Some((target, sw, sh)) = opts.surface {
            w = sw.max(1);
            h = sh.max(1);
            surface = Some(instance.create_surface(target).map_err(|e| fail(format!("create_surface: {e}")))?);
        }
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: surface.as_ref(),
            apply_limit_buckets: false,
        }))
        .map_err(|e| fail(format!("request_adapter: {e}")))?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("mtlgpu"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            experimental_features: wgpu::ExperimentalFeatures::default(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::default(),
        }))
        .map_err(|e| fail(format!("request_device: {e}")))?;

        let async_errors = Arc::new(Mutex::new(Vec::new()));
        let sink = async_errors.clone();
        device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
            sink.lock().unwrap().push(e.to_string());
        }));

        let mut layer = Layer { surface: None, w, h, pixel: PIXEL_BGRA8_UNORM, offscreen: None };
        if let Some(s) = surface {
            let mut cfg = s
                .get_default_config(&adapter, w, h)
                .ok_or_else(|| fail("surface not supported by adapter".into()))?;
            let caps = s.get_capabilities(&adapter);
            // Metal pixel formats are linear unless *_sRGB: prefer a non-sRGB swapchain format.
            if let Some(f) = [wgpu::TextureFormat::Bgra8Unorm, wgpu::TextureFormat::Rgba8Unorm]
                .into_iter()
                .find(|f| caps.formats.contains(f))
            {
                cfg.format = f;
            }
            cfg.present_mode = if opts.vsync {
                wgpu::PresentMode::Fifo
            } else if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
                wgpu::PresentMode::Immediate
            } else {
                wgpu::PresentMode::AutoNoVsync
            };
            s.configure(&device, &cfg);
            layer.pixel = wgpu_to_pixel(cfg.format);
            layer.surface = Some((s, cfg));
        }

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("mtlgpu nearest"),
            ..Default::default()
        });
        Ok(Gpu {
            instance,
            adapter,
            device,
            queue,
            sampler,
            layer,
            async_errors,
            last_error: String::new(),
            frames_presented: 0,
            devices: Table::new(Kind::Device),
            queues: Table::new(Kind::Queue),
            buffers: Table::new(Kind::Buffer),
            textures: Table::new(Kind::Texture),
            libraries: Table::new(Kind::Library),
            pipelines: Table::new(Kind::Pipeline),
            cbs: Table::new(Kind::CommandBuffer),
            encoders: Table::new(Kind::Encoder),
            drawables: Table::new(Kind::Drawable),
        })
    }

    // ---- errors ------------------------------------------------------------------------------

    pub fn last_error(&self) -> &str {
        &self.last_error
    }
    pub fn set_error(&mut self, msg: impl Into<String>) {
        self.last_error = msg.into();
    }
    fn fail<T>(&mut self, e: Error, msg: impl Into<String>) -> Result<T> {
        self.last_error = msg.into();
        Err(e)
    }
    fn bad<T>(&mut self, what: &str, h: Handle) -> Result<T> {
        self.fail(Error::InvalidHandle, format!("invalid or released {what} handle {h:#x}"))
    }
    /// Run `f`, converting wgpu validation errors raised inside it into `Error::Gpu`.
    fn scoped<T>(&mut self, f: impl FnOnce() -> T) -> Result<T> {
        let guard = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let r = f();
        if let Some(e) = pollster::block_on(guard.pop()) {
            return self.fail(Error::Gpu, e.to_string());
        }
        Ok(r)
    }
    fn take_async_errors(&mut self) -> Result<()> {
        let mut v = self.async_errors.lock().unwrap();
        if v.is_empty() {
            return Ok(());
        }
        let msg = v.join("; ");
        v.clear();
        drop(v);
        self.fail(Error::Gpu, msg)
    }

    pub fn adapter_name(&self) -> String {
        let i = self.adapter.get_info();
        format!("{} ({:?})", i.name, i.backend)
    }
    pub fn live_counts(&self) -> LiveCounts {
        LiveCounts {
            devices: self.devices.live(),
            queues: self.queues.live(),
            buffers: self.buffers.live(),
            textures: self.textures.live(),
            libraries: self.libraries.live(),
            pipelines: self.pipelines.live(),
            command_buffers: self.cbs.live(),
            encoders: self.encoders.live(),
            drawables: self.drawables.live(),
        }
    }

    // ---- release -----------------------------------------------------------------------------

    pub fn release(&mut self, kind: Kind, h: Handle) -> Result<()> {
        let ok = match kind {
            Kind::Device => self.devices.remove(h).is_some(),
            Kind::Queue => self.queues.remove(h).is_some(),
            Kind::Buffer => self.buffers.remove(h).is_some(),
            Kind::Texture => self.textures.remove(h).is_some(),
            Kind::Library => self.libraries.remove(h).is_some(),
            Kind::Pipeline => self.pipelines.remove(h).is_some(),
            Kind::CommandBuffer => self.cbs.remove(h).is_some(),
            Kind::Encoder => self.encoders.remove(h).is_some(),
            Kind::Drawable => self.drawables.remove(h).is_some(),
        };
        if ok {
            Ok(())
        } else {
            self.bad(&format!("{kind:?}"), h)
        }
    }

    // ---- device / queue ----------------------------------------------------------------------

    /// `MTLCreateSystemDefaultDevice`: this Gpu owns exactly one wgpu device; handles alias it.
    pub fn device_create_default(&mut self) -> Result<Handle> {
        self.devices.insert(())
    }
    pub fn device_new_command_queue(&mut self, dev: Handle) -> Result<Handle> {
        if self.devices.get(dev).is_none() {
            return self.bad("Device", dev);
        }
        self.queues.insert(())
    }

    // ---- buffers -----------------------------------------------------------------------------

    pub fn buffer_new(&mut self, dev: Handle, len: u64, init: Option<&[u8]>) -> Result<Handle> {
        if self.devices.get(dev).is_none() {
            return self.bad("Device", dev);
        }
        if len == 0 || len > (1 << 30) {
            return self.fail(Error::InvalidArg, format!("buffer length {len} out of range (1..=1GiB)"));
        }
        if let Some(i) = init {
            if i.len() as u64 > len {
                return self.fail(Error::InvalidArg, "initial data longer than buffer");
            }
        }
        let padded = (len + 3) & !3;
        let device = self.device.clone();
        let buf = self.scoped(|| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: padded,
                usage: wgpu::BufferUsages::VERTEX
                    | wgpu::BufferUsages::INDEX
                    | wgpu::BufferUsages::UNIFORM
                    | wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            })
        })?;
        let mut shadow = vec![0u8; padded as usize];
        if let Some(i) = init {
            shadow[..i.len()].copy_from_slice(i);
        }
        self.queue.write_buffer(&buf, 0, &shadow);
        self.buffers.insert(Buf { buf, len, shadow })
    }
    pub fn buffer_length(&mut self, b: Handle) -> Result<u64> {
        match self.buffers.get(b) {
            Some(x) => Ok(x.len),
            None => self.bad("Buffer", b),
        }
    }
    /// Metal `contents()` write: CPU bytes -> buffer (queue.write_buffer, ordered before later submits).
    pub fn buffer_write(&mut self, b: Handle, offset: u64, data: &[u8]) -> Result<()> {
        let Some(x) = self.buffers.get_mut(b) else { return self.bad("Buffer", b) };
        let end = offset.checked_add(data.len() as u64);
        if end.is_none() || end.unwrap() > x.len {
            let l = x.len;
            return self.fail(Error::InvalidArg, format!("write {offset}+{} exceeds buffer length {l}", data.len()));
        }
        if data.is_empty() {
            return Ok(());
        }
        let (o, e) = (offset as usize, offset as usize + data.len());
        x.shadow[o..e].copy_from_slice(data);
        let (a0, a1) = (o & !3, (e + 3) & !3);
        self.queue.write_buffer(&x.buf, a0 as u64, &x.shadow[a0..a1]);
        Ok(())
    }
    /// Read bytes back from the GPU copy (copy to staging, submit, poll, map).
    pub fn buffer_read(&mut self, b: Handle, offset: u64, len: usize) -> Result<Vec<u8>> {
        let Some(x) = self.buffers.get(b) else { return self.bad("Buffer", b) };
        let end = offset.checked_add(len as u64);
        if end.is_none() || end.unwrap() > x.len {
            let l = x.len;
            return self.fail(Error::InvalidArg, format!("read {offset}+{len} exceeds buffer length {l}"));
        }
        if len == 0 {
            return Ok(Vec::new());
        }
        let a0 = offset & !3;
        let a1 = (offset + len as u64 + 3) & !3;
        let src = x.buf.clone();
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: a1 - a0,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_buffer_to_buffer(&src, a0, &staging, 0, a1 - a0);
        self.queue.submit([enc.finish()]);
        let raw = self.map_read(&staging)?;
        let s = (offset - a0) as usize;
        Ok(raw[s..s + len].to_vec())
    }
    fn map_read(&mut self, staging: &wgpu::Buffer) -> Result<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        match rx.recv() {
            Ok(Ok(())) => {
                let out = match staging.slice(..).get_mapped_range() {
                    Ok(view) => view.to_vec(),
                    Err(e) => return self.fail(Error::Gpu, format!("get_mapped_range: {e}")),
                };
                staging.unmap();
                Ok(out)
            }
            Ok(Err(e)) => self.fail(Error::Gpu, format!("map_async: {e}")),
            Err(_) => self.fail(Error::Gpu, "map_async callback dropped"),
        }
    }

    // ---- textures ----------------------------------------------------------------------------

    pub fn texture_new(&mut self, dev: Handle, pixel: u32, w: u32, h: u32, usage: u32) -> Result<Handle> {
        if self.devices.get(dev).is_none() {
            return self.bad("Device", dev);
        }
        let Some(fmt) = pixel_to_wgpu(pixel) else {
            return self.fail(Error::Unsupported, format!("pixel format {pixel} unsupported (RGBA8/BGRA8 [sRGB] only)"));
        };
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return self.fail(Error::InvalidArg, format!("texture size {w}x{h} out of range (1..=8192)"));
        }
        if usage & !(USAGE_SHADER_READ | USAGE_SHADER_WRITE | USAGE_RENDER_TARGET) != 0 {
            return self.fail(Error::InvalidArg, format!("unknown usage bits {usage:#x}"));
        }
        if usage & USAGE_SHADER_WRITE != 0 {
            return self.fail(Error::Unsupported, "MTLTextureUsageShaderWrite needs compute (not implemented)");
        }
        let mut u = wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC;
        if usage & USAGE_SHADER_READ != 0 {
            u |= wgpu::TextureUsages::TEXTURE_BINDING;
        }
        if usage & USAGE_RENDER_TARGET != 0 {
            u |= wgpu::TextureUsages::RENDER_ATTACHMENT;
        }
        let device = self.device.clone();
        let tex = self.scoped(|| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: fmt,
                usage: u,
                view_formats: &[],
            })
        })?;
        self.textures.insert(Tex { tex, w, h, pixel, readable: true })
    }
    fn check_region(&mut self, w: u32, h: u32, r: Region, bpr: u32, len: usize) -> Result<usize> {
        let ok = r.w > 0
            && r.h > 0
            && r.x.checked_add(r.w).is_some_and(|e| e <= w)
            && r.y.checked_add(r.h).is_some_and(|e| e <= h);
        if !ok {
            return self.fail(Error::InvalidArg, format!("region {r:?} outside {w}x{h} texture"));
        }
        if (bpr as u64) < r.w as u64 * 4 {
            return self.fail(Error::InvalidArg, format!("bytesPerRow {bpr} < width*4"));
        }
        let need = bpr as usize * (r.h as usize - 1) + r.w as usize * 4;
        if len < need {
            return self.fail(Error::InvalidArg, format!("data length {len} < required {need}"));
        }
        Ok(need)
    }
    /// `replaceRegion:mipmapLevel:withBytes:bytesPerRow:` (level 0, 2D).
    pub fn texture_replace_region(&mut self, t: Handle, r: Region, bpr: u32, data: &[u8]) -> Result<()> {
        let Some(x) = self.textures.get(t) else { return self.bad("Texture", t) };
        let (tex, w, h) = (x.tex.clone(), x.w, x.h);
        let need = self.check_region(w, h, r, bpr, data.len())?;
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d { x: r.x, y: r.y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            &data[..need],
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(bpr), rows_per_image: Some(r.h) },
            wgpu::Extent3d { width: r.w, height: r.h, depth_or_array_layers: 1 },
        );
        Ok(())
    }
    /// `getBytes:bytesPerRow:fromRegion:mipmapLevel:`; returns `bpr*(h-1)+w*4` bytes.
    pub fn texture_get_bytes(&mut self, t: Handle, r: Region, bpr: u32) -> Result<Vec<u8>> {
        let Some(x) = self.textures.get(t) else { return self.bad("Texture", t) };
        if !x.readable {
            return self.fail(Error::Unsupported, "texture is not CPU readable (window drawable)");
        }
        let (tex, w, h) = (x.tex.clone(), x.w, x.h);
        let need = self.check_region(w, h, r, bpr, usize::MAX)?;
        let padded = align_up(r.w * 4, wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: padded as u64 * r.h as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d { x: r.x, y: r.y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(r.h),
                },
            },
            wgpu::Extent3d { width: r.w, height: r.h, depth_or_array_layers: 1 },
        );
        self.queue.submit([enc.finish()]);
        let raw = self.map_read(&staging)?;
        let mut out = vec![0u8; need];
        for row in 0..r.h as usize {
            let src = &raw[row * padded as usize..][..r.w as usize * 4];
            out[row * bpr as usize..][..r.w as usize * 4].copy_from_slice(src);
        }
        Ok(out)
    }
    pub fn texture_size(&mut self, t: Handle) -> Result<(u32, u32)> {
        match self.textures.get(t) {
            Some(x) => Ok((x.w, x.h)),
            None => self.bad("Texture", t),
        }
    }
    pub fn texture_pixel_format(&mut self, t: Handle) -> Result<u32> {
        match self.textures.get(t) {
            Some(x) => Ok(x.pixel),
            None => self.bad("Texture", t),
        }
    }

    // ---- library / pipeline ------------------------------------------------------------------

    pub fn library_new(&mut self, dev: Handle, src: LibrarySource) -> Result<Handle> {
        if self.devices.get(dev).is_none() {
            return self.bad("Device", dev);
        }
        match src {
            LibrarySource::Wgsl(s) => {
                let device = self.device.clone();
                let module = self.scoped(|| {
                    device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: None,
                        source: wgpu::ShaderSource::Wgsl(s.into()),
                    })
                })?;
                self.libraries.insert(Lib { module })
            }
            LibrarySource::Msl(_) => self.fail(Error::Unsupported, "MSL source -> WGSL translation not implemented"),
            LibrarySource::MetalLib(_) => {
                self.fail(Error::Unsupported, "metallib -> WGSL translation not implemented")
            }
        }
    }

    fn build_variant(&self, p: &PipeInner, prim: wgpu::PrimitiveTopology) -> wgpu::RenderPipeline {
        let attrs: Vec<Vec<wgpu::VertexAttribute>> = p
            .layout
            .buffers
            .iter()
            .map(|b| {
                b.attrs
                    .iter()
                    .map(|a| wgpu::VertexAttribute {
                        format: vfmt_to_wgpu(a.format).unwrap(),
                        offset: a.offset as u64,
                        shader_location: a.location,
                    })
                    .collect()
            })
            .collect();
        let bufs: Vec<Option<wgpu::VertexBufferLayout>> = p
            .layout
            .buffers
            .iter()
            .zip(attrs.iter())
            .map(|(b, a)| {
                Some(wgpu::VertexBufferLayout {
                    array_stride: b.stride as u64,
                    step_mode: if b.per_instance { wgpu::VertexStepMode::Instance } else { wgpu::VertexStepMode::Vertex },
                    attributes: a,
                })
            })
            .collect();
        self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: Some(&p.pl),
            vertex: wgpu::VertexState {
                module: &p.module,
                entry_point: Some(&p.vfn),
                compilation_options: Default::default(),
                buffers: &bufs,
            },
            primitive: wgpu::PrimitiveState { topology: prim, ..Default::default() },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &p.module,
                entry_point: Some(&p.ffn),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: p.format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        })
    }

    pub fn pipeline_new(&mut self, lib: Handle, d: &PipelineDesc) -> Result<Handle> {
        let Some(l) = self.libraries.get(lib) else { return self.bad("Library", lib) };
        let module = l.module.clone();
        let Some(format) = pixel_to_wgpu(d.color_format) else {
            return self.fail(Error::Unsupported, format!("color format {} unsupported", d.color_format));
        };
        if d.fragment_textures > 16 {
            return self.fail(Error::InvalidArg, "at most 16 fragment textures");
        }
        for (bi, b) in d.vertex_layout.buffers.iter().enumerate() {
            if b.stride == 0 || b.stride > 2048 || b.attrs.is_empty() || b.attrs.len() > 16 {
                return self.fail(Error::InvalidArg, format!("vertex buffer {bi}: bad stride/attribute count"));
            }
            for a in &b.attrs {
                if vfmt_to_wgpu(a.format).is_none() {
                    return self.fail(Error::Unsupported, format!("vertex format {} unsupported", a.format));
                }
            }
        }
        if d.vertex_layout.buffers.len() > 8 {
            return self.fail(Error::InvalidArg, "at most 8 vertex buffers");
        }
        let device = self.device.clone();
        let n = d.fragment_textures;
        let bgl = (n > 0).then(|| {
            let mut entries: Vec<wgpu::BindGroupLayoutEntry> = (0..n)
                .map(|i| wgpu::BindGroupLayoutEntry {
                    binding: i,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                })
                .collect();
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: n,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            });
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: None, entries: &entries })
        });
        let pl = {
            let bgls: Vec<Option<&wgpu::BindGroupLayout>> = bgl.iter().map(Some).collect();
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &bgls,
                immediate_size: 0,
            })
        };
        let inner = PipeInner {
            module,
            vfn: d.vertex_function.to_string(),
            ffn: d.fragment_function.to_string(),
            format,
            layout: d.vertex_layout.clone(),
            frag_tex: n,
            pl,
            bgl,
            variants: Mutex::new(HashMap::new()),
        };
        // Build the triangle variant eagerly so entry-point/layout mistakes surface here.
        let this: &Gpu = self;
        let guard = this.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let rp = this.build_variant(&inner, wgpu::PrimitiveTopology::TriangleList);
        let err = pollster::block_on(guard.pop());
        if let Some(e) = err {
            return self.fail(Error::Gpu, e.to_string());
        }
        inner.variants.lock().unwrap().insert(PRIM_TRIANGLE, rp);
        self.pipelines.insert(Arc::new(inner))
    }

    // ---- command buffers / encoders ----------------------------------------------------------

    pub fn cmdbuf_new(&mut self, queue: Handle) -> Result<Handle> {
        if self.queues.get(queue).is_none() {
            return self.bad("Queue", queue);
        }
        self.cbs.insert(Cb {
            state: CbState::Recording,
            open_encoder: false,
            passes: Vec::new(),
            present: Vec::new(),
            submission: None,
            done: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn render_encoder_new(&mut self, cb: Handle, d: &RenderPassDesc) -> Result<Handle> {
        let Some(c) = self.cbs.get(cb) else { return self.bad("CommandBuffer", cb) };
        if c.state != CbState::Recording {
            return self.fail(Error::State, "command buffer already committed");
        }
        if c.open_encoder {
            return self.fail(Error::State, "previous encoder not ended (endEncoding)");
        }
        if d.load_action > LOAD_CLEAR {
            return self.fail(Error::InvalidArg, "bad load action");
        }
        let Some(t) = self.textures.get(d.color_texture) else { return self.bad("Texture", d.color_texture) };
        let view = t.tex.create_view(&Default::default());
        self.cbs.get_mut(cb).unwrap().open_encoder = true;
        self.encoders.insert(Enc {
            cb,
            view,
            load: d.load_action,
            clear: d.clear_color,
            cmds: Vec::new(),
            cur: None,
            vbufs: HashMap::new(),
            ftex: HashMap::new(),
        })
    }

    pub fn enc_set_pipeline(&mut self, e: Handle, p: Handle) -> Result<()> {
        let Some(pipe) = self.pipelines.get(p).cloned() else { return self.bad("Pipeline", p) };
        let Some(enc) = self.encoders.get_mut(e) else { return self.bad("Encoder", e) };
        enc.cur = Some(CurPipe { pipe });
        Ok(())
    }
    pub fn enc_set_vertex_buffer(&mut self, e: Handle, b: Handle, offset: u64, index: u32) -> Result<()> {
        if index >= 8 {
            return self.fail(Error::InvalidArg, "vertex buffer index >= 8");
        }
        let Some(buf) = self.buffers.get(b) else { return self.bad("Buffer", b) };
        if offset >= buf.len {
            return self.fail(Error::InvalidArg, "vertex buffer offset beyond length");
        }
        let (wb, padded) = (buf.buf.clone(), buf.shadow.len() as u64);
        let _ = padded;
        let Some(enc) = self.encoders.get_mut(e) else { return self.bad("Encoder", e) };
        enc.cmds.push(Cmd::VBuf(index, wb, offset));
        enc.vbufs.insert(index, ());
        Ok(())
    }
    pub fn enc_set_fragment_texture(&mut self, e: Handle, t: Handle, index: u32) -> Result<()> {
        if index >= 16 {
            return self.fail(Error::InvalidArg, "fragment texture index >= 16");
        }
        let Some(tex) = self.textures.get(t) else { return self.bad("Texture", t) };
        let view = tex.tex.create_view(&Default::default());
        let Some(enc) = self.encoders.get_mut(e) else { return self.bad("Encoder", e) };
        enc.ftex.insert(index, view);
        Ok(())
    }
    pub fn enc_set_viewport(&mut self, e: Handle, v: [f32; 6]) -> Result<()> {
        let Some(enc) = self.encoders.get_mut(e) else { return self.bad("Encoder", e) };
        enc.cmds.push(Cmd::Viewport(v));
        Ok(())
    }
    pub fn enc_draw(&mut self, e: Handle, prim: u32, start: u32, count: u32, instances: u32) -> Result<()> {
        let Some(topo) = prim_to_wgpu(prim) else {
            return self.fail(Error::InvalidArg, format!("bad primitive type {prim}"));
        };
        let Some(enc) = self.encoders.get(e) else { return self.bad("Encoder", e) };
        let Some(cur) = &enc.cur else { return self.fail(Error::State, "draw without setRenderPipelineState") };
        let pipe = cur.pipe.clone();
        for i in 0..pipe.layout.buffers.len() as u32 {
            if !enc.vbufs.contains_key(&i) {
                return self.fail(Error::State, format!("vertex buffer {i} not set"));
            }
        }
        let mut bg = None;
        if let Some(bgl) = &pipe.bgl {
            let mut entries = Vec::new();
            for i in 0..pipe.frag_tex {
                let Some(v) = enc.ftex.get(&i) else {
                    return self.fail(Error::State, format!("fragment texture {i} not set"));
                };
                entries.push(wgpu::BindGroupEntry { binding: i, resource: wgpu::BindingResource::TextureView(v) });
            }
            entries.push(wgpu::BindGroupEntry {
                binding: pipe.frag_tex,
                resource: wgpu::BindingResource::Sampler(&self.sampler),
            });
            bg = Some((bgl, entries));
        }
        let bind_group = bg.map(|(bgl, entries)| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor { label: None, layout: bgl, entries: &entries })
        });
        // Pipeline variant for this topology (lazily built).
        let rp = {
            let existing = pipe.variants.lock().unwrap().get(&prim).cloned();
            match existing {
                Some(r) => r,
                None => {
                    let guard = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                    let r = self.build_variant(&pipe, topo);
                    if let Some(err) = pollster::block_on(guard.pop()) {
                        return self.fail(Error::Gpu, err.to_string());
                    }
                    pipe.variants.lock().unwrap().insert(prim, r.clone());
                    r
                }
            }
        };
        let enc = self.encoders.get_mut(e).unwrap();
        enc.cmds.push(Cmd::Pipeline(rp));
        if let Some(b) = bind_group {
            enc.cmds.push(Cmd::BindGroup(b));
        }
        enc.cmds.push(Cmd::Draw { start, count, instances });
        Ok(())
    }
    /// `endEncoding`: moves the recorded pass into the command buffer. The encoder handle is consumed
    /// (and removed from the table) so it cannot be reused.
    pub fn enc_end(&mut self, e: Handle) -> Result<()> {
        let Some(enc) = self.encoders.remove(e) else { return self.bad("Encoder", e) };
        let Some(cb) = self.cbs.get_mut(enc.cb) else { return self.bad("CommandBuffer", enc.cb) };
        cb.open_encoder = false;
        cb.passes.push(Pass { view: enc.view, load: enc.load, clear: enc.clear, cmds: enc.cmds });
        Ok(())
    }

    /// `presentDrawable:`; the present happens right after this command buffer's submit.
    pub fn cmdbuf_present(&mut self, cb: Handle, drawable: Handle) -> Result<()> {
        if self.drawables.get(drawable).is_none() {
            return self.bad("Drawable", drawable);
        }
        let Some(c) = self.cbs.get_mut(cb) else { return self.bad("CommandBuffer", cb) };
        if c.state != CbState::Recording {
            return self.fail(Error::State, "command buffer already committed");
        }
        c.present.push(drawable);
        Ok(())
    }

    /// `commit` = build wgpu CommandBuffer from the recorded passes + `Queue::submit`.
    pub fn cmdbuf_commit(&mut self, cb: Handle) -> Result<()> {
        let Some(c) = self.cbs.get_mut(cb) else { return self.bad("CommandBuffer", cb) };
        if c.state != CbState::Recording {
            return self.fail(Error::State, "command buffer already committed");
        }
        if c.open_encoder {
            return self.fail(Error::State, "commit with an open encoder (missing endEncoding)");
        }
        let passes = std::mem::take(&mut c.passes);
        let present = std::mem::take(&mut c.present);
        c.state = CbState::Committed;
        let done = c.done.clone();

        let guard = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        for pass in &passes {
            let load = match pass.load {
                LOAD_CLEAR => wgpu::LoadOp::Clear(wgpu::Color {
                    r: pass.clear[0],
                    g: pass.clear[1],
                    b: pass.clear[2],
                    a: pass.clear[3],
                }),
                _ => wgpu::LoadOp::Load,
            };
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &pass.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load, store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            for cmd in &pass.cmds {
                match cmd {
                    Cmd::Pipeline(p) => rp.set_pipeline(p),
                    Cmd::VBuf(i, b, off) => rp.set_vertex_buffer(*i, b.slice(*off..)),
                    Cmd::BindGroup(g) => rp.set_bind_group(0, g, &[]),
                    Cmd::Viewport(v) => rp.set_viewport(v[0], v[1], v[2], v[3], v[4], v[5]),
                    Cmd::Draw { start, count, instances } => rp.draw(*start..*start + *count, 0..*instances),
                }
            }
        }
        let cmdbuf = enc.finish();
        let idx = self.queue.submit([cmdbuf]);
        let err = pollster::block_on(guard.pop());
        self.queue.on_submitted_work_done(move || done.store(true, Ordering::SeqCst));
        self.cbs.get_mut(cb).unwrap().submission = Some(idx);

        for d in present {
            if let Some(dr) = self.drawables.get_mut(d) {
                if let Some(s) = dr.surf.take() {
                    self.queue.present(s);
                }
                self.frames_presented += 1;
            }
        }
        if let Some(e) = err {
            return self.fail(Error::Gpu, e.to_string());
        }
        self.take_async_errors()
    }

    /// `waitUntilCompleted` = `Device::poll(Wait { submission_index })`.
    pub fn cmdbuf_wait(&mut self, cb: Handle) -> Result<()> {
        let Some(c) = self.cbs.get(cb) else { return self.bad("CommandBuffer", cb) };
        let Some(idx) = c.submission.clone() else {
            return self.fail(Error::State, "waitUntilCompleted before commit");
        };
        let done = c.done.clone();
        let _ = self.device.poll(wgpu::PollType::Wait { submission_index: Some(idx), timeout: None });
        done.store(true, Ordering::SeqCst);
        self.take_async_errors()
    }
    pub fn cmdbuf_status(&mut self, cb: Handle) -> Result<i64> {
        let Some(c) = self.cbs.get(cb) else { return self.bad("CommandBuffer", cb) };
        if c.state != CbState::Committed {
            return Ok(STATUS_NOT_ENQUEUED);
        }
        let done = c.done.clone();
        let _ = self.device.poll(wgpu::PollType::Poll);
        Ok(if done.load(Ordering::SeqCst) { STATUS_COMPLETED } else { STATUS_COMMITTED })
    }

    // ---- layer / drawable --------------------------------------------------------------------

    pub fn layer_has_surface(&self) -> bool {
        self.layer.surface.is_some()
    }
    pub fn layer_pixel_format(&self) -> u32 {
        self.layer.pixel
    }
    pub fn layer_size(&self) -> (u32, u32) {
        (self.layer.w, self.layer.h)
    }
    /// `CAMetalLayer.drawableSize`. Reconfigures the window surface or drops the offscreen target.
    pub fn layer_set_drawable_size(&mut self, w: u32, h: u32) -> Result<()> {
        if w == 0 || h == 0 || w > 8192 || h > 8192 {
            return self.fail(Error::InvalidArg, format!("drawable size {w}x{h} out of range"));
        }
        if self.layer.w == w && self.layer.h == h {
            return Ok(());
        }
        self.layer.w = w;
        self.layer.h = h;
        self.layer.offscreen = None;
        if let Some((s, cfg)) = &mut self.layer.surface {
            cfg.width = w;
            cfg.height = h;
            s.configure(&self.device, cfg);
        }
        Ok(())
    }
    /// `nextDrawable`: the window's next swapchain image if a surface exists, else the offscreen
    /// target (a persistent texture of the layer size; readable).
    pub fn layer_next_drawable(&mut self) -> Result<Handle> {
        let (w, h, pixel) = (self.layer.w, self.layer.h, self.layer.pixel);
        if let Some((s, cfg)) = &self.layer.surface {
            use wgpu::CurrentSurfaceTexture as C;
            let st = match s.get_current_texture() {
                C::Success(t) | C::Suboptimal(t) => t,
                C::Outdated | C::Lost => {
                    s.configure(&self.device, cfg);
                    match s.get_current_texture() {
                        C::Success(t) | C::Suboptimal(t) => t,
                        _ => return self.fail(Error::Gpu, "surface lost; could not reacquire"),
                    }
                }
                C::Timeout | C::Occluded => {
                    return self.fail(Error::State, "no drawable available (occluded/timeout); skip this frame")
                }
                C::Validation => return self.fail(Error::Gpu, "surface validation error"),
            };
            let tex = st.texture.clone();
            return self.drawables.insert(Drawable { tex, surf: Some(st), w, h, pixel, readable: false });
        }
        if self.layer.offscreen.is_none() {
            let fmt = pixel_to_wgpu(pixel).unwrap();
            let t = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("offscreen drawable"),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: fmt,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            self.layer.offscreen = Some(t);
        }
        let tex = self.layer.offscreen.clone().unwrap();
        self.drawables.insert(Drawable { tex, surf: None, w, h, pixel, readable: true })
    }
    /// `drawable.texture`: returns a *new retained* texture handle the caller must release.
    pub fn drawable_texture(&mut self, d: Handle) -> Result<Handle> {
        let Some(dr) = self.drawables.get(d) else { return self.bad("Drawable", d) };
        let t = Tex { tex: dr.tex.clone(), w: dr.w, h: dr.h, pixel: dr.pixel, readable: dr.readable };
        self.textures.insert(t)
    }
}

/// Write an RGBA8 image as PNG.
pub fn write_png(path: &std::path::Path, w: u32, h: u32, rgba: &[u8]) -> std::io::Result<()> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut e = png::Encoder::new(f, w, h);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    let mut wr = e.write_header().map_err(std::io::Error::other)?;
    wr.write_image_data(rgba).map_err(std::io::Error::other)
}
