// Builds the translator (tools/a64wasm: dynarmic's A64 frontend + the IR -> WASM backend, C API a64wasm_dyn.h) with
// CMake + Ninja into OUT_DIR and links it. DYNARMIC_SRC (default external/dynarmic) and BOOST_INCLUDE (default
// third_party/boost_1_86_0 when present, else the system's boost/variant.hpp) as in tools/a64wasm/CMakeLists.txt.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let here = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo = here.join("../..").canonicalize().unwrap();
    let src = repo.join("tools/a64wasm");
    let dynarmic = std::env::var_os("DYNARMIC_SRC").map(PathBuf::from)
        .unwrap_or_else(|| repo.join("external/dynarmic"));
    let dynarmic = dynarmic.canonicalize().expect("DYNARMIC_SRC directory");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("a64wasm-build");
    let mut cfg = Command::new("cmake");
    cfg.arg("-S").arg(&src).arg("-B").arg(&out).arg("-G").arg("Ninja").arg("-DCMAKE_BUILD_TYPE=Release");
    cfg.arg(format!("-DDYNARMIC_SRC={}", dynarmic.display()));
    let boost = std::env::var("BOOST_INCLUDE").ok().or_else(|| {
        let b = repo.join("third_party/boost_1_86_0");
        b.join("boost/variant.hpp").exists().then(|| b.display().to_string())
    });
    if let Some(b) = boost {
        cfg.arg(format!("-DBOOST_INCLUDE={b}"));
    }
    assert!(cfg.status().expect("cmake").success(), "cmake configure of tools/a64wasm failed");
    assert!(
        Command::new("ninja").arg("-C").arg(&out).args(["a64wasm_core", "a64sim_interp"]).status().expect("ninja").success(),
        "building a64wasm_core and a64sim_interp failed"
    );
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=a64wasm_core");
    println!("cargo:rustc-link-lib=static=a64sim_interp");
    println!("cargo:rustc-link-lib=static=dynarmic_frontend");
    println!("cargo:rustc-link-lib=dylib={}", if cfg!(target_os = "macos") { "c++" } else { "stdc++" });
    // the translator's identity for the translation cache (src/xcache.rs): FNV-1a of the two libraries linked
    let mut id: u64 = 0xcbf2_9ce4_8422_2325;
    for lib in ["liba64wasm_core.a", "libdynarmic_frontend.a"] {
        for b in std::fs::read(out.join(lib)).expect("translator library") {
            id = (id ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    println!("cargo:rustc-env=A64WASM_BUILD_ID={id:016x}");
    for d in ["src", "include", "interp", "CMakeLists.txt"] {
        println!("cargo:rerun-if-changed={}", src.join(d).display());
    }
    // Frontend/IR/reference helpers plus the cold-block interpreter linked above.
    for input in [
        "src/dynarmic/frontend/A64", "src/dynarmic/frontend/decoder",
        "src/dynarmic/frontend/imm.cpp", "src/dynarmic/frontend/imm.h",
        "src/dynarmic/frontend/A32/a32_types.cpp", "src/dynarmic/frontend/A32/a32_types.h",
        "src/dynarmic/backend/x64/a64_interp.cpp", "src/dynarmic/backend/x64/a64_interp.h",
        "src/dynarmic/backend/x64/a64_jitstate.h", "src/dynarmic/backend/x64/nzcv_util.h",
        "src/dynarmic/ir", "src/dynarmic/common",
        "externals/mcl/include", "externals/mcl/src/assert.cpp", "externals/fmt/include",
        "src/dynarmic/CMakeLists.txt", "CMakeLists.txt",
    ] {
        println!("cargo:rerun-if-changed={}", dynarmic.join(input).display());
    }
    println!("cargo:rerun-if-env-changed=DYNARMIC_SRC");
    println!("cargo:rerun-if-env-changed=BOOST_INCLUDE");
}
