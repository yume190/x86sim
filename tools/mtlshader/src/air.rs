//! metallib -> metal2vulkan -> SPIR-V, for a chosen Vulkan device profile.

use metal2vulkan::device::{Device, DeviceDescription, DevicePolicy};
use metal2vulkan::library::Library;
use metal2vulkan::metal::PixelFormat;
use metal2vulkan::pipeline::{
    ColorAttachmentDescriptor, ComputePipeline, ComputePipelineDescriptor, FunctionDescriptor,
    RenderPipeline, RenderPipelineDescriptor, StageSource,
};
use metal2vulkan::Budget;
use std::path::PathBuf;

fn profile_path(stem: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../external/metal2vulkan/crates/metal2vulkan-validation/profiles")
        .join(format!("{stem}.json"))
}

/// Which Vulkan device the translator is told to compile for.
#[derive(Clone, Copy, Debug)]
pub enum Profile {
    /// Committed `moltenvk-m3` capture, unchanged: has bufferDeviceAddress + shaderInt64.
    NativeM3,
    /// Same capture with `bufferDeviceAddress` and `shaderInt64` forced to false, i.e. what a
    /// WebGPU-class device would honestly report for those two features.
    NoBdaNoInt64,
}

fn strip(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, val) in m.iter_mut() {
                if k == "bufferDeviceAddress" || k == "shaderInt64" {
                    *val = serde_json::Value::Bool(false);
                } else {
                    strip(val);
                }
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(strip),
        _ => {}
    }
}

pub fn description(profile: Profile) -> Result<DeviceDescription, String> {
    let p = profile_path("moltenvk-m3");
    let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    let text = match profile {
        Profile::NativeM3 => text,
        Profile::NoBdaNoInt64 => {
            let mut v: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            strip(&mut v);
            v.to_string()
        }
    };
    DeviceDescription::from_khronos_json(&text, None).map_err(|e| format!("{e:?}"))
}

pub fn device(profile: Profile, policy: DevicePolicy) -> Result<Device, String> {
    Device::from_queries(description(profile)?, policy).map_err(|e| format!("{e:?}"))
}

pub fn compile_render(device: &Device, metallib: &[u8], vs: &str, fs: &str) -> Result<RenderPipeline, String> {
    let lib = Library::parse(metallib).map_err(|e| format!("Library::parse: {e:?}"))?;
    let v = FunctionDescriptor::new(lib.function(vs).map_err(|e| format!("{e:?}"))?);
    let f = FunctionDescriptor::new(lib.function(fs).map_err(|e| format!("{e:?}"))?);
    let mut d = RenderPipelineDescriptor::new(StageSource::Function(v));
    d.fragment = Some(StageSource::Function(f));
    d.color_attachments[0] = Some(ColorAttachmentDescriptor::new(PixelFormat::RGBA8Unorm));
    device
        .compile_render_pipeline(&d, &Budget::standard())
        .map_err(|e| format!("compile_render_pipeline: {e:?}"))
}

pub fn compile_compute(device: &Device, metallib: &[u8], name: &str) -> Result<ComputePipeline, String> {
    let lib = Library::parse(metallib).map_err(|e| format!("Library::parse: {e:?}"))?;
    let k = FunctionDescriptor::new(lib.function(name).map_err(|e| format!("{e:?}"))?);
    let d = ComputePipelineDescriptor::new(StageSource::Function(k));
    device
        .compile_compute_pipeline(&d, &Budget::standard())
        .map_err(|e| format!("compile_compute_pipeline: {e:?}"))
}
