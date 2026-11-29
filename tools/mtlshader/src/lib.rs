//! Phase 4 experiment: real Apple metallib -> metal2vulkan -> SPIR-V -> naga -> WGSL -> wgpu.
//!
//! Every step returns `Result<_, String>` carrying the exact error text, so the report can show
//! where each path stops.

pub mod air;
pub mod gpu;
pub mod reference;
pub mod xlate;

use std::path::PathBuf;

/// Directory holding the metallibs `scripts/build-metallib.sh` generates.
pub fn metallib_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/metallib")
}

pub fn read_metallib(name: &str) -> Result<Vec<u8>, String> {
    let p = metallib_dir().join(format!("{name}.metallib"));
    std::fs::read(&p).map_err(|e| format!("{}: {e} (run scripts/build-metallib.sh on a Mac)", p.display()))
}

/// One line of the results matrix.
#[derive(Clone, Debug)]
pub struct Row {
    pub path: &'static str,
    pub step: String,
    pub ok: bool,
    pub detail: String,
}

impl Row {
    pub fn ok(path: &'static str, step: impl Into<String>, detail: impl Into<String>) -> Row {
        Row { path, step: step.into(), ok: true, detail: detail.into() }
    }
    pub fn fail(path: &'static str, step: impl Into<String>, detail: impl Into<String>) -> Row {
        Row { path, step: step.into(), ok: false, detail: detail.into() }
    }
    pub fn from_result<T>(path: &'static str, step: impl Into<String>, r: &Result<T, String>, ok_detail: impl Into<String>) -> Row {
        match r {
            Ok(_) => Row::ok(path, step, ok_detail),
            Err(e) => Row::fail(path, step, e.clone()),
        }
    }
}
