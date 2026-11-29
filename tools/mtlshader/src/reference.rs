//! Hand-written WGSL: the expected behaviour the translated shaders are compared with, and the vertex stage that
//! feeds the translated fragment shader (the translated vertex stage does not get through naga, see the report).

/// One triangle covering the whole target; every fragment receives COLOR at @location(0).
pub const VERTEX_WGSL: &str = r#"
struct VOut { @builtin(position) pos: vec4<f32>, @location(0) color: vec4<f32> };
@vertex fn vs_main(@builtin(vertex_index) i: u32) -> VOut {
    var p = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    var o: VOut;
    o.pos = vec4<f32>(p[i], 0.0, 1.0);
    o.color = vec4<f32>(0.25, 0.5, 0.75, 1.0);
    return o;
}
"#;
/// What tri_fragment does in MSL: return the interpolated color.
pub const FRAGMENT_WGSL: &str = r#"
@fragment fn fs_main(@location(0) color: vec4<f32>) -> @location(0) vec4<f32> { return color; }
"#;
/// What buf_add does in MSL: out[gid] = a[gid] + b[gid].
pub const ADD_WGSL: &str = r#"
@group(0) @binding(0) var<storage, read> a: array<f32>;
@group(0) @binding(1) var<storage, read> b: array<f32>;
@group(0) @binding(2) var<storage, read_write> o: array<f32>;
@compute @workgroup_size(64) fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x < arrayLength(&o)) { o[id.x] = a[id.x] + b[id.x]; }
}
"#;
