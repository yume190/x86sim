//! Portable host-call boundary between a guest (arm64 program running under a64wasm / x86Sim) and
//! the Metal-like layer.
//!
//! Calling convention (mirrored by `include/mtlgpu_guest.h`): the guest puts the function id in x16,
//! up to 8 arguments in x0..x7, executes `svc #0x100`; the host calls [`hostcall`] and writes the
//! returned `i64` to x0. `>= 0` = success value (often a handle), `< 0` = `-(Error code)`; the text
//! of the last error is retrievable with `LAST_ERROR`.
//!
//! * Handles are opaque u32 (kind in the top 4 bits, 0 = invalid); never native pointers.
//! * Pointer arguments are guest addresses (u64) paired with explicit lengths; the host copies
//!   through [`GuestMemory`] only.
//! * Floats cross as IEEE-754 binary32 bit patterns in the low 32 bits of the integer argument, so
//!   no FP register state is part of the ABI.
//! * Integers are little endian in guest memory.

use crate::*;

pub const ABI_VERSION: i64 = 1;

/// Guest memory access failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub addr: u64,
    pub len: usize,
}

/// The only way the host touches guest memory. Implementations: a64wasm linear memory, tests' Vec.
pub trait GuestMemory {
    fn read(&self, guest_addr: u64, len: usize) -> std::result::Result<Vec<u8>, Fault>;
    fn write(&mut self, guest_addr: u64, bytes: &[u8]) -> std::result::Result<(), Fault>;
}

/// Flat memory of `data.len()` bytes mapped at `base` (tests, tools).
pub struct VecMemory {
    pub base: u64,
    pub data: Vec<u8>,
}
impl VecMemory {
    pub fn new(base: u64, size: usize) -> Self {
        VecMemory { base, data: vec![0; size] }
    }
    fn range(&self, addr: u64, len: usize) -> Option<std::ops::Range<usize>> {
        let off = addr.checked_sub(self.base)? as usize;
        let end = off.checked_add(len)?;
        (end <= self.data.len()).then_some(off..end)
    }
}
impl GuestMemory for VecMemory {
    fn read(&self, addr: u64, len: usize) -> std::result::Result<Vec<u8>, Fault> {
        let r = self.range(addr, len).ok_or(Fault { addr, len })?;
        Ok(self.data[r].to_vec())
    }
    fn write(&mut self, addr: u64, bytes: &[u8]) -> std::result::Result<(), Fault> {
        let r = self.range(addr, bytes.len()).ok_or(Fault { addr, len: bytes.len() })?;
        self.data[r].copy_from_slice(bytes);
        Ok(())
    }
}

/// Function ids. Keep in sync with `include/mtlgpu_guest.h` (a test enforces it).
pub mod f {
    pub const ABI_VERSION: u32 = 0x0001;
    pub const DEVICE_CREATE: u32 = 0x0002;
    pub const DEVICE_NEW_QUEUE: u32 = 0x0003;
    pub const DEVICE_NAME: u32 = 0x0004;
    pub const LAST_ERROR: u32 = 0x0005;
    pub const RELEASE: u32 = 0x0006;
    pub const SUPPORTS: u32 = 0x0007;
    pub const BUFFER_NEW: u32 = 0x0010;
    pub const BUFFER_WRITE: u32 = 0x0011;
    pub const BUFFER_READ: u32 = 0x0012;
    pub const BUFFER_LENGTH: u32 = 0x0013;
    pub const TEXTURE_NEW: u32 = 0x0020;
    pub const TEXTURE_REPLACE_REGION: u32 = 0x0021;
    pub const TEXTURE_GET_BYTES: u32 = 0x0022;
    pub const TEXTURE_INFO: u32 = 0x0023;
    pub const LIBRARY_NEW: u32 = 0x0030;
    pub const PIPELINE_NEW: u32 = 0x0040;
    pub const CMDBUF_NEW: u32 = 0x0050;
    pub const CMDBUF_COMMIT: u32 = 0x0051;
    pub const CMDBUF_WAIT: u32 = 0x0052;
    pub const CMDBUF_STATUS: u32 = 0x0053;
    pub const CMDBUF_PRESENT: u32 = 0x0054;
    pub const ENCODER_NEW: u32 = 0x0060;
    pub const ENCODER_SET_PIPELINE: u32 = 0x0061;
    pub const ENCODER_SET_VERTEX_BUFFER: u32 = 0x0062;
    pub const ENCODER_SET_FRAGMENT_TEXTURE: u32 = 0x0063;
    pub const ENCODER_DRAW: u32 = 0x0064;
    pub const ENCODER_END: u32 = 0x0065;
    pub const ENCODER_SET_VIEWPORT: u32 = 0x0066;
    pub const LAYER_SET_SIZE: u32 = 0x0070;
    pub const LAYER_INFO: u32 = 0x0071;
    pub const LAYER_NEXT_DRAWABLE: u32 = 0x0072;
    pub const DRAWABLE_TEXTURE: u32 = 0x0073;
}

/// The single definition of the ABI: (name, id, arguments x0.., result).
/// README's table is generated from the same data (`cargo run --bin mtlgpu-demo -- --abi-table`).
pub const TABLE: &[(&str, u32, &str, &str)] = &[
    ("ABI_VERSION", f::ABI_VERSION, "-", "1"),
    ("DEVICE_CREATE", f::DEVICE_CREATE, "-", "device handle"),
    ("DEVICE_NEW_QUEUE", f::DEVICE_NEW_QUEUE, "device", "queue handle"),
    ("DEVICE_NAME", f::DEVICE_NAME, "device, dst_ptr, dst_cap", "full name length (truncated copy)"),
    ("LAST_ERROR", f::LAST_ERROR, "dst_ptr, dst_cap", "full message length (truncated copy)"),
    ("RELEASE", f::RELEASE, "kind, handle", "0"),
    ("SUPPORTS", f::SUPPORTS, "feature (1 wgsl,2 msl,3 metallib,4 compute,5 window,6 frag textures,7 depth,8 indexed draw)", "0/1"),
    ("BUFFER_NEW", f::BUFFER_NEW, "device, length, init_ptr (0=zero), init_len", "buffer handle"),
    ("BUFFER_WRITE", f::BUFFER_WRITE, "buffer, offset, src_ptr, len", "0"),
    ("BUFFER_READ", f::BUFFER_READ, "buffer, offset, dst_ptr, len", "0"),
    ("BUFFER_LENGTH", f::BUFFER_LENGTH, "buffer", "length"),
    ("TEXTURE_NEW", f::TEXTURE_NEW, "device, pixel_format, width, height, usage", "texture handle"),
    ("TEXTURE_REPLACE_REGION", f::TEXTURE_REPLACE_REGION, "texture, src_ptr, bytes_per_row, x, y, w, h, src_len", "0"),
    ("TEXTURE_GET_BYTES", f::TEXTURE_GET_BYTES, "texture, dst_ptr, bytes_per_row, x, y, w, h, dst_len", "bytes written"),
    ("TEXTURE_INFO", f::TEXTURE_INFO, "texture, what (0 width,1 height,2 pixel format)", "value"),
    ("LIBRARY_NEW", f::LIBRARY_NEW, "device, kind (0 wgsl,1 msl,2 metallib), src_ptr, src_len", "library handle"),
    ("PIPELINE_NEW", f::PIPELINE_NEW, "library, vfn_ptr, vfn_len, ffn_ptr, ffn_len, color_pixel_format, layout_ptr, layout_len", "pipeline handle"),
    ("CMDBUF_NEW", f::CMDBUF_NEW, "queue", "command buffer handle"),
    ("CMDBUF_COMMIT", f::CMDBUF_COMMIT, "cmdbuf", "0"),
    ("CMDBUF_WAIT", f::CMDBUF_WAIT, "cmdbuf", "0"),
    ("CMDBUF_STATUS", f::CMDBUF_STATUS, "cmdbuf", "0 not enqueued, 2 committed, 4 completed"),
    ("CMDBUF_PRESENT", f::CMDBUF_PRESENT, "cmdbuf, drawable", "0"),
    ("ENCODER_NEW", f::ENCODER_NEW, "cmdbuf, color_texture, load_action (0 dont-care,1 load,2 clear), r, g, b, a (f32 bits)", "encoder handle"),
    ("ENCODER_SET_PIPELINE", f::ENCODER_SET_PIPELINE, "encoder, pipeline", "0"),
    ("ENCODER_SET_VERTEX_BUFFER", f::ENCODER_SET_VERTEX_BUFFER, "encoder, buffer, offset, index", "0"),
    ("ENCODER_SET_FRAGMENT_TEXTURE", f::ENCODER_SET_FRAGMENT_TEXTURE, "encoder, texture, index", "0"),
    ("ENCODER_DRAW", f::ENCODER_DRAW, "encoder, primitive (0 pt,1 line,2 lstrip,3 tri,4 tstrip), start, count, instances", "0"),
    ("ENCODER_END", f::ENCODER_END, "encoder", "0 (handle consumed)"),
    ("ENCODER_SET_VIEWPORT", f::ENCODER_SET_VIEWPORT, "encoder, x, y, w, h, znear, zfar (f32 bits)", "0"),
    ("LAYER_SET_SIZE", f::LAYER_SET_SIZE, "width, height", "0"),
    ("LAYER_INFO", f::LAYER_INFO, "what (0 width,1 height,2 pixel format,3 has window surface)", "value"),
    ("LAYER_NEXT_DRAWABLE", f::LAYER_NEXT_DRAWABLE, "-", "drawable handle"),
    ("DRAWABLE_TEXTURE", f::DRAWABLE_TEXTURE, "drawable", "new retained texture handle (release it)"),
];

/// Pipeline layout blob (little-endian u32s):
/// `fragment_texture_count, buffer_count, { stride, step(0 vertex|1 instance), attr_count,
/// { vertex_format, offset, shader_location } * attr_count } * buffer_count`.
pub fn encode_pipeline_layout(frag_tex: u32, l: &VertexLayout) -> Vec<u8> {
    let mut w = vec![frag_tex, l.buffers.len() as u32];
    for b in &l.buffers {
        w.extend([b.stride, b.per_instance as u32, b.attrs.len() as u32]);
        for a in &b.attrs {
            w.extend([a.format, a.offset, a.location]);
        }
    }
    w.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn parse_layout(b: &[u8]) -> Option<(u32, VertexLayout)> {
    let mut words = b.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
    if b.len() % 4 != 0 {
        return None;
    }
    let frag = words.next()?;
    let n = words.next()?;
    if n > 8 {
        return None;
    }
    let mut buffers = Vec::new();
    for _ in 0..n {
        let stride = words.next()?;
        let step = words.next()?;
        let na = words.next()?;
        if na > 16 {
            return None;
        }
        let mut attrs = Vec::new();
        for _ in 0..na {
            attrs.push(VertexAttr { format: words.next()?, offset: words.next()?, location: words.next()? });
        }
        buffers.push(VertexBuffer { stride, per_instance: step == 1, attrs });
    }
    Some((frag, VertexLayout { buffers }))
}

const MAX_XFER: u64 = 1 << 28;

fn hd(a: u64) -> Handle {
    if a > u32::MAX as u64 {
        0
    } else {
        a as Handle
    }
}
fn fl(a: u64) -> f32 {
    f32::from_bits(a as u32)
}
fn u(a: u64) -> Result<u32> {
    u32::try_from(a).map_err(|_| Error::InvalidArg)
}

fn rd(gpu: &mut Gpu, mem: &dyn GuestMemory, addr: u64, len: u64) -> Result<Vec<u8>> {
    if len > MAX_XFER {
        gpu.set_error(format!("transfer of {len} bytes exceeds limit"));
        return Err(Error::InvalidArg);
    }
    if len == 0 {
        return Ok(Vec::new());
    }
    mem.read(addr, len as usize).map_err(|f| {
        gpu.set_error(format!("guest read fault at {:#x}+{}", f.addr, f.len));
        Error::Fault
    })
}
fn wr(gpu: &mut Gpu, mem: &mut dyn GuestMemory, addr: u64, bytes: &[u8]) -> Result<()> {
    mem.write(addr, bytes).map_err(|f| {
        gpu.set_error(format!("guest write fault at {:#x}+{}", f.addr, f.len));
        Error::Fault
    })
}
fn rd_str(gpu: &mut Gpu, mem: &dyn GuestMemory, addr: u64, len: u64) -> Result<String> {
    let b = rd(gpu, mem, addr, len)?;
    String::from_utf8(b).map_err(|_| {
        gpu.set_error("string argument is not UTF-8");
        Error::InvalidArg
    })
}
/// Copy `s` (truncated to `cap`) to guest memory, return its full length.
fn put_str(gpu: &mut Gpu, mem: &mut dyn GuestMemory, dst: u64, cap: u64, s: &str) -> Result<i64> {
    let n = (cap as usize).min(s.len());
    if n > 0 {
        wr(gpu, mem, dst, &s.as_bytes()[..n])?;
    }
    Ok(s.len() as i64)
}

/// Dispatch one guest call. Never panics on bad arguments; see module docs for the convention.
pub fn hostcall(gpu: &mut Gpu, func: u32, args: [u64; 8], mem: &mut dyn GuestMemory) -> i64 {
    match dispatch(gpu, func, args, mem) {
        Ok(v) => v,
        Err(e) => e.code(),
    }
}

fn dispatch(gpu: &mut Gpu, func: u32, a: [u64; 8], mem: &mut dyn GuestMemory) -> Result<i64> {
    let ok = |()| 0i64;
    Ok(match func {
        f::ABI_VERSION => ABI_VERSION,
        f::DEVICE_CREATE => gpu.device_create_default()? as i64,
        f::DEVICE_NEW_QUEUE => gpu.device_new_command_queue(hd(a[0]))? as i64,
        f::DEVICE_NAME => {
            if gpu.live_counts().devices == 0 {
                gpu.set_error("no live device");
                return Err(Error::InvalidHandle);
            }
            let n = gpu.adapter_name();
            put_str(gpu, mem, a[1], a[2], &n)?
        }
        f::LAST_ERROR => {
            let m = gpu.last_error().to_string();
            put_str(gpu, mem, a[0], a[1], &m)?
        }
        f::RELEASE => {
            let Some(k) = u32::try_from(a[0]).ok().and_then(Kind::from_u32) else {
                gpu.set_error("bad object kind");
                return Err(Error::InvalidArg);
            };
            ok(gpu.release(k, hd(a[1]))?)
        }
        f::SUPPORTS => match a[0] {
            1 | 6 => 1,
            5 => gpu.layer_has_surface() as i64,
            2 | 3 | 4 | 7 | 8 => 0,
            _ => 0,
        },
        f::BUFFER_NEW => {
            let init = if a[2] != 0 && a[3] != 0 { Some(rd(gpu, mem, a[2], a[3])?) } else { None };
            gpu.buffer_new(hd(a[0]), a[1], init.as_deref())? as i64
        }
        f::BUFFER_WRITE => {
            let d = rd(gpu, mem, a[2], a[3])?;
            ok(gpu.buffer_write(hd(a[0]), a[1], &d)?)
        }
        f::BUFFER_READ => {
            if a[3] > MAX_XFER {
                gpu.set_error("transfer too large");
                return Err(Error::InvalidArg);
            }
            let d = gpu.buffer_read(hd(a[0]), a[1], a[3] as usize)?;
            wr(gpu, mem, a[2], &d)?;
            0
        }
        f::BUFFER_LENGTH => gpu.buffer_length(hd(a[0]))? as i64,
        f::TEXTURE_NEW => gpu.texture_new(hd(a[0]), u(a[1])?, u(a[2])?, u(a[3])?, u(a[4])?)? as i64,
        f::TEXTURE_REPLACE_REGION => {
            let d = rd(gpu, mem, a[1], a[7])?;
            let r = Region { x: u(a[3])?, y: u(a[4])?, w: u(a[5])?, h: u(a[6])? };
            ok(gpu.texture_replace_region(hd(a[0]), r, u(a[2])?, &d)?)
        }
        f::TEXTURE_GET_BYTES => {
            let r = Region { x: u(a[3])?, y: u(a[4])?, w: u(a[5])?, h: u(a[6])? };
            let d = gpu.texture_get_bytes(hd(a[0]), r, u(a[2])?)?;
            if (d.len() as u64) > a[7] {
                gpu.set_error(format!("dst_len {} < required {}", a[7], d.len()));
                return Err(Error::InvalidArg);
            }
            wr(gpu, mem, a[1], &d)?;
            d.len() as i64
        }
        f::TEXTURE_INFO => match a[1] {
            0 => gpu.texture_size(hd(a[0]))?.0 as i64,
            1 => gpu.texture_size(hd(a[0]))?.1 as i64,
            2 => gpu.texture_pixel_format(hd(a[0]))? as i64,
            _ => {
                gpu.set_error("bad TEXTURE_INFO selector");
                return Err(Error::InvalidArg);
            }
        },
        f::LIBRARY_NEW => {
            let bytes = rd(gpu, mem, a[2], a[3])?;
            match a[1] {
                0 | 1 => {
                    let s = String::from_utf8(bytes).map_err(|_| {
                        gpu.set_error("library source is not UTF-8");
                        Error::InvalidArg
                    })?;
                    let src = if a[1] == 0 { LibrarySource::Wgsl(&s) } else { LibrarySource::Msl(&s) };
                    gpu.library_new(hd(a[0]), src)? as i64
                }
                2 => gpu.library_new(hd(a[0]), LibrarySource::MetalLib(&bytes))? as i64,
                _ => {
                    gpu.set_error("bad library kind");
                    return Err(Error::InvalidArg);
                }
            }
        }
        f::PIPELINE_NEW => {
            let vfn = rd_str(gpu, mem, a[1], a[2])?;
            let ffn = rd_str(gpu, mem, a[3], a[4])?;
            let blob = rd(gpu, mem, a[6], a[7])?;
            let Some((frag, layout)) = parse_layout(&blob) else {
                gpu.set_error("malformed pipeline layout blob");
                return Err(Error::InvalidArg);
            };
            gpu.pipeline_new(
                hd(a[0]),
                &PipelineDesc {
                    vertex_function: &vfn,
                    fragment_function: &ffn,
                    color_format: u(a[5])?,
                    vertex_layout: layout,
                    fragment_textures: frag,
                },
            )? as i64
        }
        f::CMDBUF_NEW => gpu.cmdbuf_new(hd(a[0]))? as i64,
        f::CMDBUF_COMMIT => ok(gpu.cmdbuf_commit(hd(a[0]))?),
        f::CMDBUF_WAIT => ok(gpu.cmdbuf_wait(hd(a[0]))?),
        f::CMDBUF_STATUS => gpu.cmdbuf_status(hd(a[0]))?,
        f::CMDBUF_PRESENT => ok(gpu.cmdbuf_present(hd(a[0]), hd(a[1]))?),
        f::ENCODER_NEW => gpu.render_encoder_new(
            hd(a[0]),
            &RenderPassDesc {
                color_texture: hd(a[1]),
                load_action: u(a[2])?,
                clear_color: [fl(a[3]) as f64, fl(a[4]) as f64, fl(a[5]) as f64, fl(a[6]) as f64],
            },
        )? as i64,
        f::ENCODER_SET_PIPELINE => ok(gpu.enc_set_pipeline(hd(a[0]), hd(a[1]))?),
        f::ENCODER_SET_VERTEX_BUFFER => ok(gpu.enc_set_vertex_buffer(hd(a[0]), hd(a[1]), a[2], u(a[3])?)?),
        f::ENCODER_SET_FRAGMENT_TEXTURE => ok(gpu.enc_set_fragment_texture(hd(a[0]), hd(a[1]), u(a[2])?)?),
        f::ENCODER_DRAW => ok(gpu.enc_draw(hd(a[0]), u(a[1])?, u(a[2])?, u(a[3])?, u(a[4])?)?),
        f::ENCODER_END => ok(gpu.enc_end(hd(a[0]))?),
        f::ENCODER_SET_VIEWPORT => {
            ok(gpu.enc_set_viewport(hd(a[0]), [fl(a[1]), fl(a[2]), fl(a[3]), fl(a[4]), fl(a[5]), fl(a[6])])?)
        }
        f::LAYER_SET_SIZE => ok(gpu.layer_set_drawable_size(u(a[0])?, u(a[1])?)?),
        f::LAYER_INFO => match a[0] {
            0 => gpu.layer_size().0 as i64,
            1 => gpu.layer_size().1 as i64,
            2 => gpu.layer_pixel_format() as i64,
            3 => gpu.layer_has_surface() as i64,
            _ => {
                gpu.set_error("bad LAYER_INFO selector");
                return Err(Error::InvalidArg);
            }
        },
        f::LAYER_NEXT_DRAWABLE => gpu.layer_next_drawable()? as i64,
        f::DRAWABLE_TEXTURE => gpu.drawable_texture(hd(a[0]))? as i64,
        _ => {
            gpu.set_error(format!("unknown hostcall function {func:#x}"));
            return Err(Error::NoFunction);
        }
    })
}
