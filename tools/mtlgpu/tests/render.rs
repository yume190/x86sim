use mtlgpu::hostcall::{self, f, hostcall, GuestMemory, VecMemory};
use mtlgpu::scene::*;
use mtlgpu::*;
use std::path::PathBuf;

const W: u32 = 256;
const H: u32 = 256;
const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const CLEAR: [f64; 4] = [0.0, 0.0, 1.0, 1.0]; // exact in 8 bits: (0,0,255,255)

fn out_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(name)
}
fn px(buf: &[u8], x: u32, y: u32) -> [u8; 4] {
    let o = ((y * W + x) * 4) as usize;
    [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
}
fn gpu() -> Gpu {
    Gpu::new_headless().expect("no wgpu adapter available")
}

fn render_direct(pixel: u32, png: &str) -> Vec<u8> {
    let mut g = gpu();
    println!("adapter: {}", g.adapter_name());
    let tri = Triangle::new(&mut g, pixel, [RED; 3], CLEAR).unwrap();
    let target = g.texture_new(tri.device, pixel, W, H, USAGE_RENDER_TARGET | USAGE_SHADER_READ).unwrap();
    let cb = tri.encode(&mut g, target).unwrap();
    g.cmdbuf_commit(cb).unwrap();
    g.cmdbuf_wait(cb).unwrap();
    assert_eq!(g.cmdbuf_status(cb).unwrap(), STATUS_COMPLETED);
    let bytes = g.texture_get_bytes(target, Region { x: 0, y: 0, w: W, h: H }, W * 4).unwrap();
    let rgba = to_rgba(pixel, &bytes);
    let path = out_path(png);
    write_png(&path, W, H, &rgba).unwrap();
    println!("wrote {}", path.display());
    g.release(Kind::CommandBuffer, cb).unwrap();
    g.release(Kind::Texture, target).unwrap();
    tri.release(&mut g);
    assert_eq!(g.live_counts(), LiveCounts::default(), "handle leak");
    rgba
}

#[test]
fn triangle_rgba8() {
    let rgba = render_direct(PIXEL_RGBA8_UNORM, "mtlgpu-triangle-rgba8.png");
    assert_eq!(px(&rgba, W / 2, H / 2), [255, 0, 0, 255], "center = triangle color");
    assert_eq!(px(&rgba, 0, 0), [0, 0, 255, 255], "corner = clear color");
    assert_eq!(px(&rgba, W - 1, H - 1), [0, 0, 255, 255]);
}

#[test]
fn triangle_bgra8_swizzle() {
    let rgba = render_direct(PIXEL_BGRA8_UNORM, "mtlgpu-triangle.png");
    assert_eq!(px(&rgba, W / 2, H / 2), [255, 0, 0, 255]);
    assert_eq!(px(&rgba, 0, 0), [0, 0, 255, 255]);
}

#[test]
fn buffer_and_texture_roundtrip() {
    let mut g = gpu();
    let dev = g.device_create_default().unwrap();
    let b = g.buffer_new(dev, 10, Some(&[1, 2, 3])).unwrap();
    g.buffer_write(b, 5, &[9, 8, 7]).unwrap(); // unaligned write
    // bytes 1..9 of [1, 2, 3, 0, 0, 9, 8, 7, 0, 0]
    assert_eq!(g.buffer_read(b, 1, 8).unwrap(), vec![2, 3, 0, 0, 9, 8, 7, 0]);
    assert_eq!(g.buffer_length(b).unwrap(), 10);
    assert_eq!(g.buffer_write(b, 8, &[1, 2, 3]), Err(Error::InvalidArg));

    let t = g.texture_new(dev, PIXEL_RGBA8_UNORM, 4, 4, USAGE_SHADER_READ).unwrap();
    let data: Vec<u8> = (0..16u8).flat_map(|i| [i, i + 1, i + 2, 255]).collect();
    g.texture_replace_region(t, Region { x: 0, y: 0, w: 4, h: 4 }, 16, &data).unwrap();
    assert_eq!(g.texture_get_bytes(t, Region { x: 0, y: 0, w: 4, h: 4 }, 16).unwrap(), data);
    // sub-region with a wider destination stride
    let sub = g.texture_get_bytes(t, Region { x: 1, y: 1, w: 2, h: 2 }, 32).unwrap();
    assert_eq!(&sub[0..8], &data[5 * 4..5 * 4 + 8]);
    assert_eq!(&sub[32..40], &data[9 * 4..9 * 4 + 8]);
    assert_eq!(g.texture_get_bytes(t, Region { x: 3, y: 3, w: 2, h: 2 }, 32), Err(Error::InvalidArg));
}

const TEXTURED_WGSL: &str = r#"
struct VOut { @builtin(position) pos: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex fn vs_main(@builtin(vertex_index) i: u32) -> VOut {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var o: VOut;
    o.pos = vec4<f32>(x * 2.0 - 1.0, y * 2.0 - 1.0, 0.0, 1.0);
    o.uv = vec2<f32>(x, 1.0 - y);
    return o;
}
@group(0) @binding(0) var t: texture_2d<f32>;
@group(0) @binding(1) var s: sampler;
@fragment fn fs_main(in: VOut) -> @location(0) vec4<f32> { return textureSample(t, s, in.uv); }
"#;

#[test]
fn fragment_texture_sampling() {
    let mut g = gpu();
    let dev = g.device_create_default().unwrap();
    let q = g.device_new_command_queue(dev).unwrap();
    let lib = g.library_new(dev, LibrarySource::Wgsl(TEXTURED_WGSL)).unwrap();
    let pipe = g
        .pipeline_new(
            lib,
            &PipelineDesc {
                vertex_function: "vs_main",
                fragment_function: "fs_main",
                color_format: PIXEL_RGBA8_UNORM,
                vertex_layout: VertexLayout::default(),
                fragment_textures: 1,
            },
        )
        .unwrap();
    let src = g.texture_new(dev, PIXEL_RGBA8_UNORM, 2, 2, USAGE_SHADER_READ).unwrap();
    let texels: [u8; 16] = [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255];
    g.texture_replace_region(src, Region { x: 0, y: 0, w: 2, h: 2 }, 8, &texels).unwrap();
    let dst = g.texture_new(dev, PIXEL_RGBA8_UNORM, W, H, USAGE_RENDER_TARGET).unwrap();
    let cb = g.cmdbuf_new(q).unwrap();
    let e = g
        .render_encoder_new(cb, &RenderPassDesc { color_texture: dst, load_action: LOAD_CLEAR, clear_color: [0.0; 4] })
        .unwrap();
    g.enc_set_pipeline(e, pipe).unwrap();
    // drawing before binding the texture is a state error, not a panic
    assert_eq!(g.enc_draw(e, PRIM_TRIANGLE, 0, 3, 1), Err(Error::State));
    g.enc_set_fragment_texture(e, src, 0).unwrap();
    g.enc_draw(e, PRIM_TRIANGLE, 0, 3, 1).unwrap();
    g.enc_end(e).unwrap();
    g.cmdbuf_commit(cb).unwrap();
    g.cmdbuf_wait(cb).unwrap();
    let out = g.texture_get_bytes(dst, Region { x: 0, y: 0, w: W, h: H }, W * 4).unwrap();
    assert_eq!(px(&out, 64, 64), [255, 0, 0, 255]);
    assert_eq!(px(&out, 192, 64), [0, 255, 0, 255]);
    assert_eq!(px(&out, 64, 192), [0, 0, 255, 255]);
    assert_eq!(px(&out, 192, 192), [255, 255, 255, 255]);
}

#[test]
fn layer_offscreen_drawable_present() {
    let mut g = gpu();
    assert!(!g.layer_has_surface());
    g.layer_set_drawable_size(W, H).unwrap();
    let fmt = g.layer_pixel_format();
    let tri = Triangle::new(&mut g, fmt, [RED; 3], CLEAR).unwrap();
    let d = g.layer_next_drawable().unwrap();
    let t = g.drawable_texture(d).unwrap();
    let cb = tri.encode(&mut g, t).unwrap();
    g.cmdbuf_present(cb, d).unwrap();
    g.cmdbuf_commit(cb).unwrap();
    g.cmdbuf_wait(cb).unwrap();
    let bytes = g.texture_get_bytes(t, Region { x: 0, y: 0, w: W, h: H }, W * 4).unwrap();
    let rgba = to_rgba(g.layer_pixel_format(), &bytes);
    assert_eq!(px(&rgba, W / 2, H / 2), [255, 0, 0, 255]);
    assert_eq!(g.frames_presented, 1);
}

// ---- purely through hostcall() --------------------------------------------------------------------

struct Guest {
    gpu: Gpu,
    mem: VecMemory,
}
const BASE: u64 = 0x4000_0000;
impl Guest {
    fn new() -> Guest {
        Guest { gpu: gpu(), mem: VecMemory::new(BASE, 1 << 20) }
    }
    fn call(&mut self, func: u32, args: &[u64]) -> i64 {
        let mut a = [0u64; 8];
        a[..args.len()].copy_from_slice(args);
        hostcall(&mut self.gpu, func, a, &mut self.mem)
    }
    fn put(&mut self, addr: u64, bytes: &[u8]) {
        self.mem.write(addr, bytes).unwrap();
    }
    fn ok(&mut self, func: u32, args: &[u64]) -> i64 {
        let r = self.call(func, args);
        assert!(r >= 0, "hostcall {func:#x} failed: {r} ({})", self.gpu.last_error());
        r
    }
}
fn fb(v: f32) -> u64 {
    v.to_bits() as u64
}

#[test]
fn triangle_through_hostcall_only() {
    let mut g = Guest::new();
    assert_eq!(g.call(f::ABI_VERSION, &[]), 1);
    let dev = g.ok(f::DEVICE_CREATE, &[]) as u64;
    let queue = g.ok(f::DEVICE_NEW_QUEUE, &[dev]) as u64;

    // guest memory layout
    let (p_wgsl, p_vtx, p_names, p_layout, p_px) = (BASE, BASE + 0x1000, BASE + 0x2000, BASE + 0x3000, BASE + 0x10000);
    g.put(p_wgsl, TRIANGLE_WGSL.as_bytes());
    let vtx = triangle_vertices([RED; 3]);
    g.put(p_vtx, &vtx);
    g.put(p_names, b"vs_mainfs_main");
    let layout = hostcall::encode_pipeline_layout(0, &triangle_layout());
    g.put(p_layout, &layout);

    let vbuf = g.ok(f::BUFFER_NEW, &[dev, vtx.len() as u64, p_vtx, vtx.len() as u64]) as u64;
    let lib = g.ok(f::LIBRARY_NEW, &[dev, 0, p_wgsl, TRIANGLE_WGSL.len() as u64]) as u64;
    let pipe = g.ok(
        f::PIPELINE_NEW,
        &[lib, p_names, 7, p_names + 7, 7, PIXEL_BGRA8_UNORM as u64, p_layout, layout.len() as u64],
    ) as u64;
    let tex = g.ok(f::TEXTURE_NEW, &[dev, PIXEL_BGRA8_UNORM as u64, W as u64, H as u64, 4]) as u64;
    let cb = g.ok(f::CMDBUF_NEW, &[queue]) as u64;
    let enc = g.ok(
        f::ENCODER_NEW,
        &[cb, tex, LOAD_CLEAR as u64, fb(0.0), fb(0.0), fb(1.0), fb(1.0)],
    ) as u64;
    g.ok(f::ENCODER_SET_PIPELINE, &[enc, pipe]);
    g.ok(f::ENCODER_SET_VERTEX_BUFFER, &[enc, vbuf, 0, 0]);
    g.ok(f::ENCODER_DRAW, &[enc, PRIM_TRIANGLE as u64, 0, 3, 1]);
    g.ok(f::ENCODER_END, &[enc]);
    g.ok(f::CMDBUF_COMMIT, &[cb]);
    g.ok(f::CMDBUF_WAIT, &[cb]);
    assert_eq!(g.call(f::CMDBUF_STATUS, &[cb]), 4);
    let n = g.ok(f::TEXTURE_GET_BYTES, &[tex, p_px, (W * 4) as u64, 0, 0, W as u64, H as u64, (W * H * 4) as u64]);
    assert_eq!(n as u32, W * H * 4);
    let bgra = g.mem.read(p_px, (W * H * 4) as usize).unwrap();
    let rgba = to_rgba(PIXEL_BGRA8_UNORM, &bgra);
    assert_eq!(px(&rgba, W / 2, H / 2), [255, 0, 0, 255]);
    assert_eq!(px(&rgba, 0, 0), [0, 0, 255, 255]);
    write_png(&out_path("mtlgpu-triangle-hostcall.png"), W, H, &rgba).unwrap();

    for (k, h) in [(7, cb), (6, pipe), (5, lib), (3, vbuf), (4, tex), (2, queue), (1, dev)] {
        g.ok(f::RELEASE, &[k, h]);
    }
    assert_eq!(g.gpu.live_counts(), LiveCounts::default());
}

#[test]
fn hostcall_errors_do_not_panic() {
    let mut g = Guest::new();
    let neg = |c: Error| c.code();
    // unknown function
    assert_eq!(g.call(0xdead, &[]), neg(Error::NoFunction));
    // bad handles of every flavour
    for func in [f::DEVICE_NEW_QUEUE, f::BUFFER_LENGTH, f::CMDBUF_COMMIT, f::CMDBUF_STATUS, f::ENCODER_END, f::DRAWABLE_TEXTURE] {
        for bad in [0u64, 1, 0x1000_0001, 0xffff_ffff, u64::MAX] {
            assert_eq!(g.call(func, &[bad]), neg(Error::InvalidHandle), "func {func:#x} handle {bad:#x}");
        }
    }
    let dev = g.ok(f::DEVICE_CREATE, &[]) as u64;
    // wrong-kind handle (a device passed as a buffer) is rejected, not aliased
    assert_eq!(g.call(f::BUFFER_LENGTH, &[dev]), neg(Error::InvalidHandle));
    // use after release / double release
    let buf = g.ok(f::BUFFER_NEW, &[dev, 16, 0, 0]) as u64;
    g.ok(f::RELEASE, &[3, buf]);
    assert_eq!(g.call(f::BUFFER_LENGTH, &[buf]), neg(Error::InvalidHandle));
    assert_eq!(g.call(f::RELEASE, &[3, buf]), neg(Error::InvalidHandle));
    assert!(g.gpu.last_error().contains("released"));
    // a new buffer never reuses the released handle
    let buf2 = g.ok(f::BUFFER_NEW, &[dev, 16, 0, 0]) as u64;
    assert_ne!(buf, buf2);
    // bad release kind, bad argument, out-of-range, guest memory fault
    assert_eq!(g.call(f::RELEASE, &[99, buf2]), neg(Error::InvalidArg));
    assert_eq!(g.call(f::BUFFER_NEW, &[dev, 0, 0, 0]), neg(Error::InvalidArg));
    assert_eq!(g.call(f::BUFFER_WRITE, &[buf2, 0, 0xdead_0000, 4]), neg(Error::Fault));
    assert_eq!(g.call(f::BUFFER_READ, &[buf2, 0, 0xdead_0000, 4]), neg(Error::Fault));
    assert_eq!(g.call(f::BUFFER_WRITE, &[buf2, 12, BASE, 8]), neg(Error::InvalidArg));
    assert_eq!(g.call(f::TEXTURE_NEW, &[dev, 1234, 4, 4, 4]), neg(Error::Unsupported));
    // MSL / metallib: reported unsupported, never crash
    g.put(BASE, b"kernel void k() {}");
    assert_eq!(g.call(f::LIBRARY_NEW, &[dev, 1, BASE, 18]), neg(Error::Unsupported));
    assert_eq!(g.call(f::LIBRARY_NEW, &[dev, 2, BASE, 18]), neg(Error::Unsupported));
    // invalid WGSL -> GPU error with a message
    g.put(BASE, b"this is not wgsl");
    assert_eq!(g.call(f::LIBRARY_NEW, &[dev, 0, BASE, 16]), neg(Error::Gpu));
    let n = g.ok(f::LAST_ERROR, &[BASE + 0x100, 512]);
    assert!(n > 0);
    // command buffer state errors
    let q = g.ok(f::DEVICE_NEW_QUEUE, &[dev]) as u64;
    let cb = g.ok(f::CMDBUF_NEW, &[q]) as u64;
    assert_eq!(g.call(f::CMDBUF_WAIT, &[cb]), neg(Error::State));
    g.ok(f::CMDBUF_COMMIT, &[cb]);
    assert_eq!(g.call(f::CMDBUF_COMMIT, &[cb]), neg(Error::State));
    // an encoder cannot be used after endEncoding
    let tex = g.ok(f::TEXTURE_NEW, &[dev, PIXEL_RGBA8_UNORM as u64, 8, 8, 4]) as u64;
    let cb2 = g.ok(f::CMDBUF_NEW, &[q]) as u64;
    let enc = g.ok(f::ENCODER_NEW, &[cb2, tex, 2, 0, 0, 0, 0]) as u64;
    assert_eq!(g.call(f::CMDBUF_COMMIT, &[cb2]), neg(Error::State)); // encoder still open
    assert_eq!(g.call(f::ENCODER_DRAW, &[enc, 3, 0, 3, 1]), neg(Error::State)); // no pipeline
    g.ok(f::ENCODER_END, &[enc]);
    assert_eq!(g.call(f::ENCODER_END, &[enc]), neg(Error::InvalidHandle));
    // no window surface in the headless test; drawable still works offscreen
    assert_eq!(g.call(f::SUPPORTS, &[5]), 0);
    assert_eq!(g.call(f::SUPPORTS, &[2]), 0);
}

/// The C header and the Rust ABI table must agree on every function id.
#[test]
fn header_matches_table() {
    let hdr = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("include/mtlgpu_guest.h")).unwrap();
    let mut found = std::collections::BTreeMap::new();
    for line in hdr.lines() {
        if let Some(rest) = line.strip_prefix("#define MTLGPU_FN_") {
            let mut it = rest.split_whitespace();
            let name = it.next().unwrap().to_string();
            let val = u32::from_str_radix(it.next().unwrap().trim_start_matches("0x"), 16).unwrap();
            found.insert(name, val);
        }
    }
    assert_eq!(found.len(), hostcall::TABLE.len());
    for (name, id, _, _) in hostcall::TABLE {
        assert_eq!(found.get(*name), Some(id), "header id for {name}");
        // and a wrapper exists for it
        let wrapper = format!("MTLGPU_FN_{name},");
        assert!(hdr.contains(&wrapper), "no wrapper for {name}");
    }
    let ids: std::collections::BTreeSet<_> = hostcall::TABLE.iter().map(|t| t.1).collect();
    assert_eq!(ids.len(), hostcall::TABLE.len(), "duplicate ids");
}
