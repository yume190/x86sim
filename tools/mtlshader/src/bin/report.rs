//! mtlshader-report: runs every step of the shader translation experiment and prints the results matrix
//! (markdown). Real metallibs from Apple's compiler (scripts/build-metallib.sh) go through metal2vulkan (AIR ->
//! SPIR-V), naga (SPIR-V -> WGSL) and are executed on wgpu; the outputs are compared with hand-written WGSL.
//! Exit status 1 if a step that is expected to work fails (the expected failures are documented, not errors).

use metal2vulkan::device::DevicePolicy;
use mtlshader::*;
use std::collections::HashMap;

fn validated_wgsl(module: &naga::Module) -> Result<String, String> {
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
        .validate(module)
        .map_err(|e| format!("naga validate: {e:?}"))?;
    naga::back::wgsl::write_string(module, &info, naga::back::wgsl::WriterFlags::empty()).map_err(|e| format!("naga wgsl-out: {e}"))
}

/// naga spv-in turns the SPIR-V WorkgroupSize spec-constant composite into a `const` whose initializer composes
/// override expressions (invalid: a const must be const-evaluable). Pins every such vec3<u32> const and the entry
/// points to `size`, the threadgroup size the dispatch uses. Returns how many constants it rewrote.
fn pin_workgroup_size(m: &mut naga::Module, size: [u32; 3]) -> usize {
    use naga::{Expression, Literal, Span};
    for ep in m.entry_points.iter_mut() {
        ep.workgroup_size = size;
    }
    let targets: Vec<_> = m.constants.iter()
        .filter(|(_, c)| matches!(&m.global_expressions[c.init], Expression::Compose { components, .. }
            if components.len() == 3 && components.iter().any(|e| matches!(m.global_expressions[*e], Expression::Override(_)))))
        .map(|(h, _)| h)
        .collect();
    for &h in &targets {
        let ty = m.constants[h].ty;
        let lits: Vec<_> = size.iter().map(|&v| m.global_expressions.append(Expression::Literal(Literal::U32(v)), Span::UNDEFINED)).collect();
        let init = m.global_expressions.append(Expression::Compose { ty, components: lits }, Span::UNDEFINED);
        m.constants.get_mut(h).init = init;
    }
    targets.len()
}
fn short(s: &str) -> String {
    let s = s.replace('\n', " ").replace('|', "\\|");
    if s.len() > 220 { format!("{}…", &s[..220]) } else { s }
}

fn main() {
    let mut rows: Vec<Row> = Vec::new();
    let mut unexpected = false;
    let (tri, add) = match (read_metallib("triangle"), read_metallib("add")) {
        (Ok(t), Ok(a)) => (t, a),
        (Err(e), _) | (_, Err(e)) => {
            println!("cannot run: {e}");
            std::process::exit(1);
        }
    };
    rows.push(Row::ok("A", "real metallib (xcrun metal + metallib)", format!("triangle.metallib {} B, add.metallib {} B, magic {:?}", tri.len(), add.len(), String::from_utf8_lossy(&tri[..4]))));
    let g = match gpu::gpu() {
        Ok(g) => g,
        Err(e) => {
            println!("no GPU: {e}");
            std::process::exit(1);
        }
    };

    // ---- references first: they prove the harness
    let px = |v: &[u8]| -> [u8; 4] { let o = (32 * 64 + 32) * 4; [v[o], v[o + 1], v[o + 2], v[o + 3]] };
    let reference_px = gpu::render(&g, reference::VERTEX_WGSL, reference::FRAGMENT_WGSL, "fs_main").map(|v| px(&v));
    rows.push(Row::from_result("ref", "hand-written WGSL triangle on wgpu", &reference_px, format!("center {:?}", reference_px.as_ref().ok())));
    let a: Vec<f32> = (0..256).map(|i| i as f32 * 0.5).collect();
    let b: Vec<f32> = (0..256).map(|i| 1000.0 - i as f32).collect();
    let want: Vec<f32> = a.iter().zip(&b).map(|(x, y)| x + y).collect();
    let reference_add = gpu::compute_add(&g, reference::ADD_WGSL, "main", &a, &b, 0, &HashMap::new(), 4);
    let ok = reference_add.as_ref().is_ok_and(|v| *v == want);
    rows.push(if ok { Row::ok("ref", "hand-written WGSL buffer add on wgpu", "256 sums correct") } else { Row::fail("ref", "hand-written WGSL buffer add on wgpu", format!("{reference_add:?}")) });
    unexpected |= reference_px.is_err() || !ok;

    // ---- Path A, Vulkan profile as the translator expects it (bufferDeviceAddress + int64)
    match air::device(air::Profile::NativeM3, DevicePolicy::default()).and_then(|d| air::compile_render(&d, &tri, "tri_vertex", "tri_fragment")) {
        Err(e) => { rows.push(Row::fail("A", "metal2vulkan render pipeline (moltenvk-m3 profile)", e)); unexpected = true; }
        Ok(p) => {
            rows.push(Row::ok("A", "metal2vulkan render pipeline (moltenvk-m3 profile)", format!("{} stages of SPIR-V", p.stages.len())));
            for s in &p.stages {
                let stage = format!("{:?}", s.stage);
                let is_fs = stage.contains("FRAGMENT");
                match xlate::spirv_to_wgsl(&s.spirv) {
                    Err(e) => {
                        rows.push(Row::fail("A", format!("{stage}: SPIR-V -> naga -> WGSL"), e));
                        unexpected |= is_fs;  // the vertex stage is expected to fail (BDA)
                    }
                    Ok(wgsl) if is_fs => {
                        rows.push(Row::ok("A", format!("{stage}: SPIR-V -> naga -> WGSL (validated)"), format!("{} lines of WGSL", wgsl.lines().count())));
                        let got = gpu::render(&g, reference::VERTEX_WGSL, &wgsl, "main").map(|v| px(&v));
                        match (&got, &reference_px) {
                            (Ok(x), Ok(r)) if x == r => rows.push(Row::ok("A", "translated tri_fragment executed on wgpu", format!("center {x:?} = hand-written reference"))),
                            _ => { rows.push(Row::fail("A", "translated tri_fragment executed on wgpu", format!("{got:?} vs reference {reference_px:?}"))); unexpected = true; }
                        }
                    }
                    Ok(_) => rows.push(Row::ok("A", format!("{stage}: SPIR-V -> naga -> WGSL"), "validated")),
                }
            }
        }
    }
    // ---- what a WebGPU device can honestly report: no bufferDeviceAddress, no int64
    let nobda = air::device(air::Profile::NoBdaNoInt64, DevicePolicy::default())
        .and_then(|d| air::compile_compute(&d, &add, "buf_add"));
    rows.push(Row::from_result("A", "no BDA/int64 profile, default policy: buf_add", &nobda, "compiled"));
    let resident = air::device(air::Profile::NoBdaNoInt64, DevicePolicy::RESIDENT_TABLES);
    match resident.as_ref().map_err(|e| e.clone()).and_then(|d| air::compile_compute(d, &add, "buf_add")) {
        Err(e) => { rows.push(Row::fail("A", "no BDA/int64 + RESIDENT_TABLES: buf_add", e)); unexpected = true; }
        Ok(c) => {
            rows.push(Row::ok("A", "no BDA/int64 + RESIDENT_TABLES: buf_add", format!("SPIR-V {} words; push range {:?}", c.stage.spirv.len(), c.interface.push.first().and_then(|p| p.push_range))));
            match xlate::parse(&c.stage.spirv) {
                Err(e) => { rows.push(Row::fail("A", "buf_add SPIR-V -> naga", e)); unexpected = true; }
                Ok(mut m) => {
                    rows.push(Row::from_result("A", "buf_add naga validation as translated", &validated_wgsl(&m), "validated"));
                    // the workgroup size is a SPIR-V spec constant (WorkgroupSize built-in), which naga cannot carry
                    // as WGSL: pin it to the size the overrides will hold
                    let pinned = pin_workgroup_size(&mut m, [64, 1, 1]);
                    let w = validated_wgsl(&m);
                    rows.push(Row::from_result("A", "buf_add: WorkgroupSize const + entry pinned to (64,1,1), naga validation", &w, format!("validated ({pinned} const rewritten)")));
                    if let Ok(wgsl) = w {
                        let imm = m.global_variables.iter().find(|(_, v)| v.space == naga::AddressSpace::Immediate)
                            .map(|(_, v)| m.types[v.ty].inner.size(m.to_ctx())).unwrap_or(0);
                        // overrides 0..2: the threadgroup size the MSL dispatch would carry
                        let consts: HashMap<String, f64> = [("0", 64.0), ("1", 1.0), ("2", 1.0)].iter().map(|(k, v)| (k.to_string(), *v)).collect();
                        let got = gpu::compute_add(&g, &wgsl, "main", &a, &b, imm, &consts, 4);
                        match &got {
                            Ok(v) if *v == want => rows.push(Row::ok("A", "translated buf_add executed on wgpu (native, IMMEDIATES feature)", format!("256 sums = reference; immediates {imm} B zero (dispatch region, slot offsets)"))),
                            Ok(v) => { rows.push(Row::fail("A", "translated buf_add executed on wgpu", format!("wrong sums: first {:?}, want {:?}", &v[..4], &want[..4]))); unexpected = true; }
                            Err(e) => { rows.push(Row::fail("A", "translated buf_add executed on wgpu", e.clone())); unexpected = true; }
                        }
                    }
                }
            }
            match air::compile_render(resident.as_ref().unwrap(), &tri, "tri_vertex", "tri_fragment") {
                Err(e) => rows.push(Row::fail("A", "no BDA/int64 + RESIDENT_TABLES: render pipeline", e)),
                Ok(p) => for s in &p.stages {
                    let r = xlate::spirv_to_wgsl(&s.spirv);
                    rows.push(Row::from_result("A", format!("RESIDENT_TABLES {:?}: SPIR-V -> naga -> WGSL", s.stage), &r, "validated"));
                },
            }
        }
    }
    // ---- Path B: there is no MSL frontend in naga (front::wgsl, spv, glsl only), so MSL source cannot be fed in
    rows.push(Row::fail("B", "MSL source -> WGSL", "naga has no MSL frontend (front::{wgsl, spv, glsl}); not attempted"));

    println!("adapter: {}\n", g.adapter_name);
    println!("| path | step | result | detail |\n|---|---|---|---|");
    for r in &rows {
        println!("| {} | {} | {} | {} |", r.path, r.step, if r.ok { "pass" } else { "FAIL" }, short(&r.detail));
    }
    std::process::exit(if unexpected { 1 } else { 0 });
}
