//! Executes translated shaders on wgpu (headless) and reads the results back.

use std::collections::HashMap;

pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub adapter_name: String,
}

pub fn gpu() -> Result<Gpu, String> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        .map_err(|e| format!("adapter: {e}"))?;
    let want = wgpu::Features::IMMEDIATES & adapter.features();
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: want,
        required_limits: wgpu::Limits { max_immediate_size: adapter.limits().max_immediate_size, ..Default::default() },
        ..Default::default()
    }))
    .map_err(|e| format!("device: {e}"))?;
    Ok(Gpu { adapter_name: adapter.get_info().name, device, queue })
}

/// Runs `f` with wgpu validation errors captured; returns them instead of panicking.
fn scoped<T>(g: &Gpu, f: impl FnOnce() -> T) -> Result<T, String> {
    let scope = g.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let v = f();
    match pollster::block_on(scope.pop()) {
        Some(e) => Err(format!("wgpu: {e}")),
        None => Ok(v),
    }
}

fn read_buffer(g: &Gpu, src: &wgpu::Buffer, size: u64) -> Result<Vec<u8>, String> {
    let staging = g.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = g.device.create_command_encoder(&Default::default());
    enc.copy_buffer_to_buffer(src, 0, &staging, 0, size);
    g.queue.submit([enc.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    staging.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    let _ = g.device.poll(wgpu::PollType::wait_indefinitely());
    rx.recv().map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
    let v = staging.slice(..).get_mapped_range().map_err(|e| e.to_string())?.to_vec();
    Ok(v)
}

/// Renders a full-screen-ish triangle with `vs_wgsl` (entry vs_main) and `fs_wgsl` (entry `fs_entry`) into a
/// 64x64 RGBA8 target cleared to black; returns the RGBA bytes.
pub fn render(g: &Gpu, vs_wgsl: &str, fs_wgsl: &str, fs_entry: &str) -> Result<Vec<u8>, String> {
    const N: u32 = 64;
    let vs = scoped(g, || g.device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("vs"), source: wgpu::ShaderSource::Wgsl(vs_wgsl.into()) }))?;
    let fs = scoped(g, || g.device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("fs"), source: wgpu::ShaderSource::Wgsl(fs_wgsl.into()) }))?;
    let pipe = scoped(g, || {
        g.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: None,
            vertex: wgpu::VertexState { module: &vs, entry_point: Some("vs_main"), compilation_options: Default::default(), buffers: &[] },
            fragment: Some(wgpu::FragmentState {
                module: &fs,
                entry_point: Some(fs_entry),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        })
    })?;
    let tex = g.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: N, height: N, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let out = g.device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (N * N * 4) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let view = tex.create_view(&Default::default());
    let mut enc = g.device.create_command_encoder(&Default::default());
    {
        let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
            })],
            ..Default::default()
        });
        rp.set_pipeline(&pipe);
        rp.draw(0..3, 0..1);
    }
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo { buffer: &out, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(N * 4), rows_per_image: None } },
        wgpu::Extent3d { width: N, height: N, depth_or_array_layers: 1 },
    );
    g.queue.submit([enc.finish()]);
    read_buffer(g, &out, (N * N * 4) as u64)
}

/// Dispatches `wgsl`'s compute entry `entry` over `n` f32 elements: bindings 0 and 1 read `a` and `b`, binding 2 is
/// written; `immediates` (zero-filled, `immediate_size` bytes) and `constants` (override id -> value) as given.
pub fn compute_add(
    g: &Gpu,
    wgsl: &str,
    entry: &str,
    a: &[f32],
    b: &[f32],
    immediate_size: u32,
    constants: &HashMap<String, f64>,
    workgroups: u32,
) -> Result<Vec<f32>, String> {
    use wgpu::util::DeviceExt;
    let module = scoped(g, || g.device.create_shader_module(wgpu::ShaderModuleDescriptor { label: Some("cs"), source: wgpu::ShaderSource::Wgsl(wgsl.into()) }))?;
    let storage = |data: &[u8], extra: wgpu::BufferUsages| {
        g.device.create_buffer_init(&wgpu::util::BufferInitDescriptor { label: None, contents: data, usage: wgpu::BufferUsages::STORAGE | extra })
    };
    let ba = storage(bytemuck::cast_slice(a), wgpu::BufferUsages::empty());
    let bb = storage(bytemuck::cast_slice(b), wgpu::BufferUsages::empty());
    let bo = storage(&vec![0u8; a.len() * 4], wgpu::BufferUsages::COPY_SRC);
    let entry_of = |binding: u32, read_only: bool| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Storage { read_only }, has_dynamic_offset: false, min_binding_size: None },
        count: None,
    };
    let bgl = g.device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &[entry_of(0, true), entry_of(1, true), entry_of(2, false)],
    });
    let layout = scoped(g, || {
        g.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: None, bind_group_layouts: &[Some(&bgl)], immediate_size })
    })?;
    let consts: Vec<(&str, f64)> = constants.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    let pipe = scoped(g, || {
        g.device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: Some(&layout),
            module: &module,
            entry_point: Some(entry),
            compilation_options: wgpu::PipelineCompilationOptions { constants: &consts, ..Default::default() },
            cache: None,
        })
    })?;
    let bg = g.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &bgl,
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: ba.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 1, resource: bb.as_entire_binding() },
            wgpu::BindGroupEntry { binding: 2, resource: bo.as_entire_binding() },
        ],
    });
    let mut enc = g.device.create_command_encoder(&Default::default());
    scoped(g, || {
        let mut cp = enc.begin_compute_pass(&Default::default());
        cp.set_pipeline(&pipe);
        cp.set_bind_group(0, &bg, &[]);
        if immediate_size > 0 {
            cp.set_immediates(0, &vec![0u8; immediate_size as usize]);
        }
        cp.dispatch_workgroups(workgroups, 1, 1);
    })?;
    g.queue.submit([enc.finish()]);
    let raw = read_buffer(g, &bo, (a.len() * 4) as u64)?;
    Ok(bytemuck::cast_slice(&raw).to_vec())
}
