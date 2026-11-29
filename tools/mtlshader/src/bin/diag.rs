//! mtlshader-diag: prints the WGSL each translation path produces (input for the report's execution steps).
use metal2vulkan::device::DevicePolicy;
use mtlshader::*;

fn main() {
    let tri = read_metallib("triangle").unwrap();
    let add = read_metallib("add").unwrap();
    let d = air::device(air::Profile::NativeM3, DevicePolicy::default()).unwrap();
    let p = air::compile_render(&d, &tri, "tri_vertex", "tri_fragment").unwrap();
    for s in &p.stages {
        println!("== native-m3 {:?}\n{}", s.stage, xlate::spirv_to_wgsl(&s.spirv).unwrap_or_else(|e| e));
    }
    let d = air::device(air::Profile::NoBdaNoInt64, DevicePolicy::RESIDENT_TABLES).unwrap();
    let c = air::compile_compute(&d, &add, "buf_add").unwrap();
    println!("== resident compute interface {:#?}", c.interface);
    let mut m = xlate::parse(&c.stage.spirv).unwrap();
    for ep in m.entry_points.iter_mut() {
        ep.workgroup_size = [64, 1, 1];
    }
    for (h, c) in m.constants.iter() { println!("const {h:?} {c:?} init={:?} ty={:?}", m.global_expressions[c.init], m.types[c.ty]); }
    println!("== resident compute (workgroup 64)\n{}", xlate::lenient_wgsl(&m).unwrap_or_else(|e| e));
}
