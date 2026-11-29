//! SPIR-V -> naga IR -> WGSL.

pub fn spirv_to_wgsl(words: &[u32]) -> Result<String, String> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let opts = naga::front::spv::Options { adjust_coordinate_space: false, strict_capabilities: true, block_ctx_dump_prefix: None };
    let module = naga::front::spv::parse_u8_slice(&bytes, &opts).map_err(|e| format!("naga spv-in: {e}"))?;
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
        .validate(&module)
        .map_err(|e| format!("naga validate: {e:?}"))?;
    naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())
        .map_err(|e| format!("naga wgsl-out: {e}"))
}

/// Diagnostic only: parse with naga but skip validation, so the unvalidated module can be shown.
pub fn spirv_to_wgsl_unvalidated(words: &[u32]) -> Result<String, String> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let opts = naga::front::spv::Options { adjust_coordinate_space: false, strict_capabilities: false, block_ctx_dump_prefix: None };
    let module = naga::front::spv::parse_u8_slice(&bytes, &opts).map_err(|e| format!("naga spv-in: {e}"))?;
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::empty(), naga::valid::Capabilities::all())
        .validate(&module)
        .map_err(|e| format!("naga validate(lenient): {e:?}"))?;
    naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())
        .map_err(|e| format!("naga wgsl-out: {e}"))
}

/// Diagnostic only: Debug dump of the parsed (unvalidated) naga module.
pub fn spirv_to_naga_debug(words: &[u32]) -> Result<String, String> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let opts = naga::front::spv::Options { adjust_coordinate_space: false, strict_capabilities: false, block_ctx_dump_prefix: None };
    let module = naga::front::spv::parse_u8_slice(&bytes, &opts).map_err(|e| format!("naga spv-in: {e}"))?;
    let mut s = String::new();
    for (h, g) in module.global_variables.iter() { s += &format!("global {h:?}: {:?} space={:?} binding={:?} ty={:?}\n", g.name, g.space, g.binding, module.types[g.ty]); }
    for (h, c) in module.constants.iter() { s += &format!("const {h:?}: {c:?}\n"); }
    for (h, c) in module.overrides.iter() { s += &format!("override {h:?}: {c:?}\n"); }
    for ep in &module.entry_points { s += &format!("entry {} {:?} wg={:?} wg_over={:?}\nresult={:?}\n", ep.name, ep.stage, ep.workgroup_size, ep.workgroup_size_overrides, ep.function.result); }
    Ok(s)
}

pub fn parse(words: &[u32]) -> Result<naga::Module, String> {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let opts = naga::front::spv::Options { adjust_coordinate_space: false, strict_capabilities: false, block_ctx_dump_prefix: None };
    naga::front::spv::parse_u8_slice(&bytes, &opts).map_err(|e| format!("naga spv-in: {e}"))
}

pub fn lenient_wgsl(module: &naga::Module) -> Result<String, String> {
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::empty(), naga::valid::Capabilities::all())
        .validate(module).map_err(|e| format!("naga validate(lenient): {e:?}"))?;
    naga::back::wgsl::write_string(module, &info, naga::back::wgsl::WriterFlags::empty()).map_err(|e| format!("naga wgsl-out: {e}"))
}
