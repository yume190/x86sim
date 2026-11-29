//! The shared "hello triangle" scene used by tests, demo and bench (Rust-API path).

use crate::*;

pub const TRIANGLE_WGSL: &str = r#"
struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
};
@vertex
fn vs_main(@location(0) pos: vec2<f32>, @location(1) color: vec4<f32>) -> VOut {
    var o: VOut;
    o.pos = vec4<f32>(pos, 0.0, 1.0);
    o.color = color;
    return o;
}
@fragment
fn fs_main(in: VOut) -> @location(0) vec4<f32> {
    return in.color;
}
"#;

/// Interleaved `float2 position; float4 color` x 3 (stride 24).
pub fn triangle_vertices(colors: [[f32; 4]; 3]) -> Vec<u8> {
    let pos = [[-0.8f32, -0.8], [0.8, -0.8], [0.0, 0.8]];
    let mut out = Vec::with_capacity(72);
    for (p, c) in pos.iter().zip(colors.iter()) {
        for v in p.iter().chain(c.iter()) {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

pub fn triangle_layout() -> VertexLayout {
    VertexLayout {
        buffers: vec![VertexBuffer {
            stride: 24,
            per_instance: false,
            attrs: vec![
                VertexAttr { format: VFMT_FLOAT2, offset: 0, location: 0 },
                VertexAttr { format: VFMT_FLOAT4, offset: 8, location: 1 },
            ],
        }],
    }
}

pub struct Triangle {
    pub device: Handle,
    pub queue: Handle,
    pub vbuf: Handle,
    pub library: Handle,
    pub pipeline: Handle,
    pub clear: [f64; 4],
}

impl Triangle {
    pub fn new(gpu: &mut Gpu, color_format: u32, colors: [[f32; 4]; 3], clear: [f64; 4]) -> Result<Triangle> {
        let device = gpu.device_create_default()?;
        let queue = gpu.device_new_command_queue(device)?;
        let vbuf = gpu.buffer_new(device, 72, Some(&triangle_vertices(colors)))?;
        let library = gpu.library_new(device, LibrarySource::Wgsl(TRIANGLE_WGSL))?;
        let pipeline = gpu.pipeline_new(
            library,
            &PipelineDesc {
                vertex_function: "vs_main",
                fragment_function: "fs_main",
                color_format,
                vertex_layout: triangle_layout(),
                fragment_textures: 0,
            },
        )?;
        Ok(Triangle { device, queue, vbuf, library, pipeline, clear })
    }

    /// Records (does not commit) one frame into `target`; returns the command buffer.
    pub fn encode(&self, gpu: &mut Gpu, target: Handle) -> Result<Handle> {
        let cb = gpu.cmdbuf_new(self.queue)?;
        let enc = gpu.render_encoder_new(
            cb,
            &RenderPassDesc { color_texture: target, load_action: LOAD_CLEAR, clear_color: self.clear },
        )?;
        gpu.enc_set_pipeline(enc, self.pipeline)?;
        gpu.enc_set_vertex_buffer(enc, self.vbuf, 0, 0)?;
        gpu.enc_draw(enc, PRIM_TRIANGLE, 0, 3, 1)?;
        gpu.enc_end(enc)?;
        Ok(cb)
    }

    pub fn release(self, gpu: &mut Gpu) {
        let _ = gpu.release(Kind::Pipeline, self.pipeline);
        let _ = gpu.release(Kind::Library, self.library);
        let _ = gpu.release(Kind::Buffer, self.vbuf);
        let _ = gpu.release(Kind::Queue, self.queue);
        let _ = gpu.release(Kind::Device, self.device);
    }
}

/// Convert BGRA8/RGBA8 bytes (per pixel format) to RGBA for PNG output.
pub fn to_rgba(pixel: u32, bytes: &[u8]) -> Vec<u8> {
    let mut v = bytes.to_vec();
    if pixel == PIXEL_BGRA8_UNORM || pixel == PIXEL_BGRA8_UNORM_SRGB {
        for px in v.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
    }
    v
}

impl Triangle {
    /// One full frame as an app would do it: nextDrawable -> encode -> presentDrawable -> commit ->
    /// waitUntilCompleted; releases every per-frame object. `Error::State` = skip (window occluded).
    pub fn frame(&self, gpu: &mut Gpu) -> Result<()> {
        let d = gpu.layer_next_drawable()?;
        let r = (|| {
            let t = gpu.drawable_texture(d)?;
            let cb = self.encode(gpu, t);
            let r = cb.and_then(|cb| {
                let r = gpu.cmdbuf_present(cb, d).and_then(|_| gpu.cmdbuf_commit(cb)).and_then(|_| gpu.cmdbuf_wait(cb));
                let _ = gpu.release(Kind::CommandBuffer, cb);
                r
            });
            let _ = gpu.release(Kind::Texture, t);
            r
        })();
        let _ = gpu.release(Kind::Drawable, d);
        r
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
    pub n: usize,
    pub min: f64,
    pub avg: f64,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
}
/// Summarise samples (any unit). Sorts `v`.
pub fn summarize(v: &mut [f64]) -> Stats {
    if v.is_empty() {
        return Stats::default();
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let at = |q: f64| v[(((v.len() - 1) as f64) * q).round() as usize];
    Stats { n: v.len(), min: v[0], avg: v.iter().sum::<f64>() / v.len() as f64, p50: at(0.5), p95: at(0.95), max: v[v.len() - 1] }
}

/// Process resident set size in KiB (Linux /proc, macOS `ps`); None elsewhere.
pub fn rss_kib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string("/proc/self/status").ok()?;
        let l = s.lines().find(|l| l.starts_with("VmRSS:"))?;
        return l.split_whitespace().nth(1)?.parse().ok();
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("ps").args(["-o", "rss=", "-p", &std::process::id().to_string()]).output().ok()?;
        return String::from_utf8_lossy(&out.stdout).trim().parse().ok();
    }
    #[allow(unreachable_code)]
    None
}
