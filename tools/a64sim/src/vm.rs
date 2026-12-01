//! The execution engine: translation on demand, the dispatcher, host -> guest calls and the svc entry.
//!
//! Translated code lives in many small wasm modules (one per batch, tools/a64wasm dyn.cpp) sharing env.memory and
//! env.table. A block runs until it reaches a pc no module has: it stores that pc in the CpuState and returns to the
//! dispatcher here, which translates a batch from there, enters its blocks into the pc hash table that translated
//! code probes (abi::dyn::kHash) and calls the block.
//! A64SIM_PROFILE=1 emits per-task translation/compile/instantiate/dispatch clocks and host-thread CPU time;
//! the memory base in each record lets vmmap attribute file-backed and private residency to each guest store.
//! A64SIM_INTERP=N runs cold blocks natively up to N times before translation (default 128, 0 disables it).
//! Unsupported instructions and guest memory faults resume in the translator at the first unexecuted PC.

use crate::mem::Mem;
use crate::sys::Sys;
use crate::xcache;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wasmtime::*;

// tools/a64wasm/src/abi.h
pub const STATE: u64 = 0x10000;
pub const HASH: u64 = 0x100000;
const HASH_BITS: u32 = 22;
const HASH_MUL: u64 = 0x9E37_79B9_7F4A_7C15;
pub const K_SP: u64 = 31 * 8;
pub const K_PC: u64 = 32 * 8;
pub const K_HALT: u64 = 268;
pub const K_FPCR: u64 = 276;
pub const K_FPSR: u64 = 280;
pub const K_TPIDRRO: u64 = 296;
pub const K_Q: u64 = 320;
pub const K_MONITOR: u64 = 832;
pub const K_BUDGET: u64 = 840;
pub const STATE_SIZE: usize = 848;
/// LR of host -> guest calls: returning there ends the call (never translated: __PAGEZERO)
pub const EXIT_PC: u64 = 0xffff_fff0;
/// batch settings of a64wasm_translate: blocks per batch, bounds-checked guest accesses
pub const BATCH_BLOCKS: u32 = 256;
pub const CHECKED: i32 = 1;

/// Native unwind registration is quadratic in libunwind when thousands of small modules are unloaded. Disable it
/// by default; A64SIM_NATIVE_UNWIND=1 restores it for system-unwinder debugging. Wasmtime's Wasm backtraces still
/// use its required frame pointers. Eager table initialization removes the lazy-funcref slow path from every
/// cross-batch tail call; block_at reads every new entry anyway. A serialized module records these settings, and
/// one compiled with others is recompiled (xcache.rs).
pub fn configure(cfg: &mut Config) -> Result<()> {
    cfg.table_lazy_init(false);
    cfg.native_unwind_info(match std::env::var("A64SIM_NATIVE_UNWIND").as_deref() {
        Ok("1") => true,
        Ok("0") | Err(std::env::VarError::NotPresent) => false,
        _ => bail!("A64SIM_NATIVE_UNWIND: expected 0 or 1"),
    });
    if let Ok(value) = std::env::var("A64SIM_WASM_OPT_LEVEL") {
        cfg.cranelift_opt_level(match value.as_str() {
            "none" => OptLevel::None,
            "speed" => OptLevel::Speed,
            "speed_and_size" => OptLevel::SpeedAndSize,
            _ => bail!("A64SIM_WASM_OPT_LEVEL: expected none, speed or speed_and_size"),
        });
    }
    if let Ok(value) = std::env::var("A64SIM_WASM_REGALLOC") {
        cfg.cranelift_regalloc_algorithm(match value.as_str() {
            "backtracking" => RegallocAlgorithm::Backtracking,
            "single_pass" => RegallocAlgorithm::SinglePass,
            _ => bail!("A64SIM_WASM_REGALLOC: expected backtracking or single_pass"),
        });
    }
    if let Ok(value) = std::env::var("A64SIM_COMPILE_PARALLEL") {
        cfg.parallel_compilation(match value.as_str() {
            "0" => false,
            "1" => true,
            _ => bail!("A64SIM_COMPILE_PARALLEL: expected 0 or 1"),
        });
    }
    Ok(())
}

mod ffi {
    use std::os::raw::{c_char, c_int, c_void};
    pub type Read32 = extern "C" fn(*mut c_void, u64, *mut u32) -> c_int;
    #[repr(C)]
    pub struct Batch {
        _p: [u8; 0],
    }
    extern "C" {
        pub fn a64sim_interp_block(base: *mut u8) -> c_int;
        pub fn a64wasm_translate(ctx: *mut c_void, rd: Read32, pc: u64, max: u32, checked: c_int) -> *mut Batch;
        pub fn a64wasm_runtime_wasm(len: *mut usize) -> *const u8;
        pub fn a64wasm_batch_wasm(b: *const Batch, len: *mut usize) -> *const u8;
        pub fn a64wasm_batch_blocks(b: *const Batch) -> usize;
        pub fn a64wasm_batch_pc(b: *const Batch, i: usize) -> u64;
        pub fn a64wasm_batch_guest_insns(b: *const Batch) -> usize;
        pub fn a64wasm_batch_unsupported(b: *const Batch) -> usize;
        pub fn a64wasm_batch_unsupported_pc(b: *const Batch, i: usize) -> u64;
        pub fn a64wasm_batch_unsupported_op(b: *const Batch, i: usize) -> *const c_char;
        pub fn a64wasm_batch_error(b: *const Batch) -> *const c_char;
        pub fn a64wasm_batch_free(b: *mut Batch);
        pub fn a64wasm_vop(op: c_int, a: *const u8, b: *const u8, out: *mut u8);
        pub fn a64wasm_crc32(op: c_int, crc: u32, value: u64) -> u32;
        pub fn a64wasm_fp(op: u32, a: u64, b: u64, c: u64, fpcr: u32, fpsr: *mut u32) -> u64;
        pub fn a64wasm_fpv(op: u32, a: *const u8, b: *const u8, c: *const u8, out: *mut u8, fpcr: u32, fpsr: *mut u32);
        pub fn a64wasm_vint(op: u32, a: *const u8, b: *const u8, out: *mut u8) -> i32;
    }
}

#[derive(Default)]
pub struct Stats {
    pub batches: u64,
    pub cached_batches: u64,  // taken from the translation cache
    pub memory_batches: u64,
    pub memory_modules: u64,
    pub blocks: u64,
    pub guest_insns: u64,
    pub wasm_bytes: u64,
    pub translate_ns: u64,
    pub compile_ns: u64,
    pub instantiate_ns: u64,
    pub register_ns: u64,
    pub execute_ns: u64, // guest execution including host calls, excluding nested translation and scheduler waits
    pub schedule_ns: u64,
    pub entries: u64,
    pub svcs: u64,
    pub host_ns: u64, // outer host handlers; a subset of execute_ns, including callbacks and lock waits
}

pub struct Host {
    pub mem: Mem,
    pub table: Option<Table>, // set once the store exists
    pub linker: Option<Arc<Linker<Host>>>,
    funcs: Vec<Option<TypedFunc<(), ()>>>,
    batches: Vec<Arc<xcache::Batch>>, // keeps reusable metadata alive as long as this process's instances
    known: HashMap<u64, u32>,
    /// Native executions before a PC is translated; zero disables the cold tier.
    interp_limit: u32,
    interp_counts: HashMap<u64, u32>,
    /// filled slots of the guest-visible block hash (HASH); see hash_insert
    hash_used: u32,
    pub unsupported: HashMap<u64, String>,
    pub sys: Sys,
    pub stats: Stats,
    pub trace: bool,
    pub depth: u32,
    pub stack_top: u64,
    profile: Option<Profile>,
}

impl Host {
    pub fn new(mem: Mem, table: Option<Table>, sys: Sys, trace: bool) -> Host {
        let interp_limit = std::env::var("A64SIM_INTERP").ok().and_then(|s| s.parse().ok()).unwrap_or(128);
        Host { mem, table, linker: None, funcs: vec![None], batches: Vec::new(), known: HashMap::new(), hash_used: 0, unsupported: HashMap::new(), sys,
               interp_limit, interp_counts: HashMap::new(),
               stats: Stats::default(), trace, depth: 0, stack_top: 0, profile: Profile::new() }
    }
    /// Interpret a cold PC once. Unsupported instructions and faults leave PC at the translation boundary.
    fn interpret(&mut self) -> bool {
        if self.interp_limit == 0 { return false; }
        let pc = self.pc();
        if self.known.contains_key(&pc) { return false; }
        let count = self.interp_counts.entry(pc).or_default();
        if *count >= self.interp_limit { return false; }
        // Code another process or an earlier run translated is ready: load it rather than interpret it first.
        if *count == 0 && xcache::cached(pc) { *count = self.interp_limit; return false; }
        // A preemption without executing does not consume this PC's cold-tier allowance.
        let budget = self.mem.r32(STATE + K_BUDGET) as i32 - 1;
        if budget <= 0 {
            self.mem.w32(STATE + K_BUDGET, 0);
            return true;
        }
        *count += 1;
        let started = self.profile.as_ref().filter(|p| p.execution_depth == 0).map(|_| Instant::now());
        let fallback = unsafe { ffi::a64sim_interp_block(self.mem.base) } != 0;
        if let Some(started) = started { self.stats.execute_ns += started.elapsed().as_nanos() as u64; }
        if fallback {
            // Translate immediately at the first unsupported/faulting instruction, including after a supported prefix.
            false
        } else {
            self.mem.w32(STATE + K_BUDGET, budget as u32);
            true
        }
    }
    pub fn x(&self, i: usize) -> u64 {
        self.mem.r64(STATE + 8 * i as u64)
    }
    pub fn set_x(&self, i: usize, v: u64) {
        self.mem.w64(STATE + 8 * i as u64, v)
    }
    pub fn sp(&self) -> u64 {
        self.mem.r64(STATE + K_SP)
    }
    pub fn set_sp(&self, v: u64) {
        self.mem.w64(STATE + K_SP, v)
    }
    pub fn pc(&self) -> u64 {
        self.mem.r64(STATE + K_PC)
    }
    pub fn set_pc(&self, v: u64) {
        self.mem.w64(STATE + K_PC, v)
    }
    /// d register i (low 64 bits of v[i])
    pub fn d(&self, i: usize) -> u64 {
        self.mem.r64(STATE + K_Q + 16 * i as u64)
    }
    pub fn set_d(&self, i: usize, v: u64) {
        self.mem.w64(STATE + K_Q + 16 * i as u64, v);
        self.mem.w64(STATE + K_Q + 16 * i as u64 + 8, 0);
    }
    /// variadic / 9th+ argument k: the k-th 8-byte stack slot at the call
    pub fn stack_arg(&self, k: usize) -> u64 {
        self.mem.r64(self.sp() + 8 * k as u64)
    }
    /// Translated code finds indirect-branch targets here by linear probing until the pc or an empty slot (a miss
    /// exits to block_at, which looks in `known`). A full table would never end a probe for a new pc, here or in the
    /// guest's lookup: past 3/4 load, blocks go only into `known` (SpringBoard passes 2^20 blocks).
    fn hash_insert(&mut self, pc: u64, idx: u32) {
        let mut s = ((pc >> 2).wrapping_mul(HASH_MUL)) >> (64 - HASH_BITS);
        loop {
            let e = HASH + 16 * s;
            let k = self.mem.r64(e);
            if k == pc {
                self.mem.w32(e + 8, idx);
                return;
            }
            if k == 0 {
                if self.hash_used >= (1 << HASH_BITS) / 4 * 3 { return; }
                self.hash_used += 1;
                self.mem.w32(e + 8, idx);
                self.mem.w64(e, pc);
                return;
            }
            s = (s + 1) & ((1 << HASH_BITS) - 1);
        }
    }
    fn profile(&mut self, force: bool) {
        let Some(p) = &mut self.profile else { return; };
        let now = Instant::now();
        if now.duration_since(p.last) < Duration::from_millis(500) && (!force || p.batches == self.stats.batches) { return; }
        p.last = now;
        p.batches = self.stats.batches;
        let s = &self.stats;
        let (pc, lr) = if self.mem.base.is_null() { (0, 0) }
            else { (self.mem.r64(STATE + K_PC), self.mem.r64(STATE + 30 * 8)) };
        eprintln!("a64sim: profile task={} base={:#x} age_ms={:.3} cpu_ms={:.3} translate_ms={:.3} compile_ms={:.3} instantiate_ms={:.3} register_ms={:.3} execute_ms={:.3} schedule_ms={:.3} batches={} disk={} memory={} modules={} host_ms={:.3} pc={:#x} lr={:#x}",
            self.sys.task, self.mem.base as usize, now.duration_since(p.started).as_secs_f64() * 1000.0,
            thread_cpu_ns().saturating_sub(p.cpu_started) as f64 / 1e6, s.translate_ns as f64 / 1e6,
            s.compile_ns as f64 / 1e6, s.instantiate_ns as f64 / 1e6, s.register_ns as f64 / 1e6,
            s.execute_ns as f64 / 1e6, s.schedule_ns as f64 / 1e6, s.batches, s.cached_batches - s.memory_batches,
            s.memory_batches, s.memory_modules, s.host_ns as f64 / 1e6, pc, lr);
        let mut top = [(0u64, 0usize); 4];
        for (i, call) in p.calls.iter().enumerate() {
            for slot in 0..top.len() {
                if call.ns > top[slot].0 {
                    top.copy_within(slot..3, slot + 1);
                    top[slot] = (call.ns, i);
                    break;
                }
            }
        }
        for (ns, i) in top {
            if ns == 0 { continue; }
            eprintln!("a64sim: profile_call task={} name={} calls={} wall_ms={:.3}",
                self.sys.task, self.sys.thunks[i].name, p.calls[i].count, ns as f64 / 1e6);
        }
    }
}

/// Opt-in boot profiling keeps phase clocks out of the dispatcher unless A64SIM_PROFILE is set.
struct Profile {
    started: Instant,
    last: Instant,
    cpu_started: u64,
    batches: u64,
    execution_depth: u32,
    host_depth: u32,
    calls: Vec<CallStats>,
}

#[derive(Clone, Copy, Default)]
struct CallStats { count: u64, ns: u64 }

impl Profile {
    fn new() -> Option<Self> {
        std::env::var_os("A64SIM_PROFILE").map(|_| {
            let now = Instant::now();
            Self { started: now, last: now, cpu_started: thread_cpu_ns(), batches: u64::MAX, execution_depth: 0,
                host_depth: 0, calls: Vec::new() }
        })
    }
}

fn thread_cpu_ns() -> u64 {
    crate::thread::host_cpu_ns()
}

impl Drop for Host {
    fn drop(&mut self) { self.profile(true); }
}

struct Ctx {
    mem: Mem,
    seen: Option<RefCell<xcache::Inputs>>,  // recorded for the translation cache
}
fn read_word(mem: Mem, a: u64) -> Option<u32> {
    (a >= crate::mem::WINDOW_LO && a + 4 <= crate::mem::WINDOW_HI).then(|| mem.r32(a))
}
extern "C" fn read32(ctx: *mut std::ffi::c_void, a: u64, out: *mut u32) -> i32 {
    let c = unsafe { &*(ctx as *const Ctx) };
    let w = read_word(c.mem, a);
    if let Some(s) = &c.seen {
        s.borrow_mut().reads.insert(a, w);
    }
    match w {
        Some(v) => {
            unsafe { *out = v };
            1
        }
        None => 0,
    }
}

/// The batch at pc, validated against this process's instruction words (it depends on nothing else).
fn translate(h: &Host, pc: u64) -> Result<(Arc<xcache::Batch>, xcache::Source)> {
    xcache::batch(pc, |a| read_word(h.mem, a), || {
        let ctx = Ctx { mem: h.mem, seen: xcache::enabled().then(RefCell::default) };
        let batch = unsafe { ffi::a64wasm_translate(&ctx as *const Ctx as *mut _, read32, pc, BATCH_BLOCKS, CHECKED) };
        struct Free(*mut ffi::Batch);
        impl Drop for Free {
            fn drop(&mut self) {
                unsafe { ffi::a64wasm_batch_free(self.0) }
            }
        }
        let _free = Free(batch);
        let t = unsafe {
            let e = ffi::a64wasm_batch_error(batch);
            if !e.is_null() {
                bail!("translating pc {pc:#x}: {}", std::ffi::CStr::from_ptr(e).to_string_lossy());
            }
            let mut len = 0usize;
            let wasm = std::slice::from_raw_parts(ffi::a64wasm_batch_wasm(batch, &mut len), len).to_vec();
            let pcs = (0..ffi::a64wasm_batch_blocks(batch)).map(|i| ffi::a64wasm_batch_pc(batch, i)).collect();
            let unsupported = (0..ffi::a64wasm_batch_unsupported(batch))
                .map(|i| (ffi::a64wasm_batch_unsupported_pc(batch, i),
                          std::ffi::CStr::from_ptr(ffi::a64wasm_batch_unsupported_op(batch, i)).to_string_lossy().into_owned()))
                .collect();
            xcache::Translation { wasm, pcs, guest_insns: ffi::a64wasm_batch_guest_insns(batch) as u64, unsupported }
        };
        Ok((t, ctx.seen.map(RefCell::into_inner).unwrap_or_default()))
    })
}

/// table index of the block at pc, translating a batch from there if needed
fn block_at(cx: &mut impl AsContextMut<Data = Host>, pc: u64) -> Result<u32> {
    if let Some(&i) = cx.as_context().data().known.get(&pc) {
        return Ok(i);
    }
    let t0 = std::time::Instant::now();
    let table = cx.as_context().data().table.unwrap();
    let base = table.size(cx.as_context()) as u32;
    let (batch, source) = translate(cx.as_context().data(), pc)?;
    let t = &batch.translation;
    let n = t.pcs.len();
    let t1 = std::time::Instant::now();
    let engine = cx.as_context().engine().clone();
    let (module, shared_module) = batch.module(&engine).map_err(|e| format_err!("compiling the batch at {pc:#x}: {e:?}"))?;
    let compiled = Instant::now();
    table.grow(&mut *cx, n as u64, Ref::Func(None))?;
    // the module has no table position of its own: its blocks go to the new elements (env.table_base)
    let mut linker = (*cx.as_context().data().linker.clone().unwrap()).clone();
    let table_base = Global::new(&mut *cx, GlobalType::new(ValType::I32, Mutability::Const), Val::I32(base as i32))?;
    linker.define(&*cx, "env", "table_base", table_base)?;
    linker.instantiate(&mut *cx, &module)?;
    perf_map(&module, pc);
    let t2 = std::time::Instant::now();
    let mut funcs = Vec::with_capacity(n);
    for i in 0..n {
        let f = table.get(&mut *cx, (base as usize + i) as u64).and_then(|r| r.as_func().flatten().copied());
        funcs.push(f.map(|f| f.typed::<(), ()>(&*cx)).transpose()?);
    }
    let mut ctx = cx.as_context_mut();
    let h = ctx.data_mut();
    for (i, f) in funcs.into_iter().enumerate() {
        let idx = base + i as u32;
        h.known.insert(t.pcs[i], idx);
        h.hash_insert(t.pcs[i], idx);
        if h.funcs.len() <= idx as usize {
            h.funcs.resize(idx as usize + 1, None);
        }
        h.funcs[idx as usize] = f;
    }
    h.unsupported.extend(t.unsupported.iter().cloned());
    h.stats.batches += 1;
    h.stats.cached_batches += (source != xcache::Source::Fresh) as u64;
    h.stats.memory_batches += (source == xcache::Source::Memory) as u64;
    h.stats.memory_modules += shared_module as u64;
    h.stats.blocks += n as u64;
    h.stats.guest_insns += t.guest_insns;
    h.stats.wasm_bytes += t.wasm.len() as u64;
    h.stats.translate_ns += (t1 - t0).as_nanos() as u64;
    h.stats.compile_ns += (compiled - t1).as_nanos() as u64;
    h.stats.instantiate_ns += (t2 - compiled).as_nanos() as u64;
    h.stats.register_ns += t2.elapsed().as_nanos() as u64;
    if h.trace {
        eprintln!("a64sim: batch at {pc:#x}: {n} blocks, {} bytes{}", t.wasm.len(), match source {
            xcache::Source::Fresh => "", xcache::Source::Disk => " (cached)", xcache::Source::Memory => " (shared)",
        });
    }
    if xcache::sharing() { h.batches.push(batch); }
    Ok(h.known[&pc])
}

/// A64SIM_PERFMAP=1: each batch's machine code range goes to /tmp/perf-<pid>.map ("start size batch_<pc>"), so a
/// host sampler (macOS `sample`, perf) can attribute JIT frames to the guest function the batch starts at.
fn perf_map(module: &Module, pc: u64) {
    use std::io::Write as _;
    static MAP: std::sync::LazyLock<Option<std::sync::Mutex<std::fs::File>>> = std::sync::LazyLock::new(|| {
        std::env::var("A64SIM_PERFMAP").is_ok_and(|v| v == "1").then(|| {
            let path = format!("/tmp/perf-{}.map", std::process::id());
            std::fs::OpenOptions::new().create(true).append(true).open(path).map(std::sync::Mutex::new).ok()
        }).flatten()
    });
    if let Some(file) = MAP.as_ref() {
        let text = module.text();
        let _ = writeln!(file.lock().unwrap(), "{:x} {:x} batch_{pc:x}", text.as_ptr() as usize, text.len());
    }
}

/// runs guest code until the thread that calls this (the owner of the loop) reaches stop_pc. Other guest threads
/// run here too when the owner waits or its budget runs out (thread.rs).
pub fn run_until(cx: &mut impl AsContextMut<Data = Host>, stop_pc: u64) -> Result<()> {
    let owner = cx.as_context().data().sys.th.cur;
    cx.as_context_mut().data_mut().sys.th.list[owner].loops += 1;
    let r = run_loop(cx, owner, stop_pc);
    cx.as_context_mut().data_mut().sys.th.list[owner].loops -= 1;
    r
}

fn run_loop(cx: &mut impl AsContextMut<Data = Host>, owner: usize, stop_pc: u64) -> Result<()> {
    use crate::thread::{finish_current, schedule, Status, THREAD_EXIT_PC};
    loop {
        let finished = {
            let ctx = cx.as_context();
            let h = ctx.data();
            let cur = h.sys.th.cur;
            h.pc() == THREAD_EXIT_PC && cur != owner && h.sys.th.list[cur].status == Status::Runnable
        };
        if finished { finish_current(&mut *cx)?; }
        {
            let mut ctx = cx.as_context_mut();
            let h = ctx.data_mut();
            h.profile(false);
            h.mem.w32(STATE + K_HALT, 0);
            let cur = h.sys.th.cur;
            let pc = h.pc();
            let runnable = h.sys.th.list[cur].status == Status::Runnable;
            if cur == owner && pc == stop_pc && runnable {
                return Ok(());
            }
            if h.sys.th.list[cur].status != Status::Runnable || h.mem.r32(STATE + K_BUDGET) as i32 <= 0 {
                let timed = h.profile.is_some();
                if timed { h.profile(true); }
                let started = timed.then(Instant::now);
                h.sys.th.pause_cpu();
                let result = schedule(h, owner);
                h.sys.th.resume_cpu();
                if let Some(started) = started { h.stats.schedule_ns += started.elapsed().as_nanos() as u64; }
                result?;
                continue;
            }
        }
        if cx.as_context_mut().data_mut().interpret() { continue; }
        let pc = cx.as_context().data().pc();
        let idx = block_at(cx, pc)?;
        let f = cx.as_context().data().funcs[idx as usize].clone().ok_or_else(|| format_err!("no function at {idx}"))?;
        cx.as_context_mut().data_mut().stats.entries += 1;
        if cx.as_context().data().profile.is_none() {
            f.call(&mut *cx, ())?;
            continue;
        }
        let started = {
            let mut ctx = cx.as_context_mut();
            let h = ctx.data_mut();
            let phases = h.stats.translate_ns + h.stats.compile_ns + h.stats.instantiate_ns + h.stats.register_ns + h.stats.schedule_ns;
            h.profile.as_mut().and_then(|p| {
                p.execution_depth += 1;
                (p.execution_depth == 1).then(|| (Instant::now(), phases))
            })
        };
        let result = f.call(&mut *cx, ());
        {
            let mut ctx = cx.as_context_mut();
            let h = ctx.data_mut();
            if let Some(p) = &mut h.profile { p.execution_depth -= 1; }
            if let Some((started, phases)) = started {
                let nested = h.stats.translate_ns + h.stats.compile_ns + h.stats.instantiate_ns + h.stats.register_ns + h.stats.schedule_ns - phases;
                h.stats.execute_ns += (started.elapsed().as_nanos() as u64).saturating_sub(nested);
            }
        }
        result?;
    }
}

/// calls the guest function at pc with integer arguments (9th+ on the stack) and returns x0. The whole CpuState is
/// restored afterwards, so a handler of the caller's svc can call into the guest (callbacks, initializers).
pub fn call_guest(cx: &mut impl AsContextMut<Data = Host>, pc: u64, args: &[u64]) -> Result<u64> {
    let mut saved = [0u8; STATE_SIZE];
    {
        let mut ctx = cx.as_context_mut();
        let h = ctx.data_mut();
        saved.copy_from_slice(h.mem.bytes(STATE, STATE_SIZE));
        let sp = if h.depth == 0 { h.stack_top } else { (h.sp() - 128) & !15 };
        let extra = args.len().saturating_sub(8) as u64;
        let sp = (sp - 8 * extra) & !15;
        for (i, &a) in args.iter().enumerate() {
            if i < 8 {
                h.set_x(i, a);
            } else {
                h.mem.w64(sp + 8 * (i as u64 - 8), a);
            }
        }
        h.set_x(30, EXIT_PC);
        h.set_sp(sp);
        h.set_pc(pc);
        h.depth += 1;
    }
    let r = run_until(cx, EXIT_PC);
    let mut ctx = cx.as_context_mut();
    let h = ctx.data_mut();
    h.depth -= 1;
    r?;
    let x0 = h.x(0);
    h.mem.bytes(STATE, STATE_SIZE).copy_from_slice(&saved);
    Ok(x0)
}

/// continues a guest call whose CpuState was restored (a dyld launch snapshot, dsnap.rs) until it returns to EXIT_PC
/// and returns x0; `before` is the CpuState to leave behind, as call_guest restores its caller's
pub fn resume_guest(cx: &mut impl AsContextMut<Data = Host>, before: &[u8]) -> Result<u64> {
    cx.as_context_mut().data_mut().depth += 1;
    let r = run_until(cx, EXIT_PC);
    let mut ctx = cx.as_context_mut();
    let h = ctx.data_mut();
    h.depth -= 1;
    r?;
    let x0 = h.x(0);
    h.mem.bytes(STATE, STATE_SIZE).copy_from_slice(before);
    Ok(x0)
}

/// the runtime module's helpers ("rt": umulh .. bswap64), which every batch imports instead of compiling its own:
/// compiled once per engine, instantiated once per process
pub fn link_runtime(store: &mut Store<Host>, linker: &mut Linker<Host>) -> Result<()> {
    static RUNTIME: std::sync::Mutex<Option<Module>> = std::sync::Mutex::new(None);
    let module = {
        let mut slot = RUNTIME.lock().unwrap();
        match slot.as_ref().filter(|m| Engine::same(m.engine(), store.engine())) {
            Some(m) => m.clone(),
            None => {
                let mut len = 0usize;
                let wasm = unsafe { std::slice::from_raw_parts(ffi::a64wasm_runtime_wasm(&mut len), len) };
                slot.insert(Module::new(store.engine(), wasm)?).clone()
            }
        }
    };
    let instance = linker.instantiate(&mut *store, &module)?;
    linker.instance(&mut *store, "rt", instance)?;
    Ok(())
}

/// the imports every translated module takes besides memory and table
pub fn link_imports(linker: &mut Linker<Host>) -> Result<()> {
    linker.func_wrap("a64", "die", |c: Caller<'_, Host>, msg: i32, v: i64| -> Result<()> {
        let h = c.data();
        let what = match msg {
            0 => format!("guest memory fault at {v:#x} (pc of the block {:#x}, lr {:#x})", h.pc(), h.x(30)),
            2 => format!("unsupported instruction in the block at {v:#x}: {} (word {:#010x}, lr {:#x})",
                         h.unsupported.get(&(v as u64)).map(String::as_str).unwrap_or("undecodable instruction"),
                         h.mem.r32(v as u64), h.x(30)),
            4 => format!("guest exception (brk/udf/undefined) at {v:#x}"),
            _ => format!("runtime error {msg} at {v:#x}"),
        };
        if msg == 0 || msg == 4 {
            eprintln!("a64sim: fault task={} x0={:#x} x1={:#x} x2={:#x} x3={:#x} x19={:#x} x20={:#x} fp={:#x} sp={:#x}",
                h.sys.task, h.x(0), h.x(1), h.x(2), h.x(3), h.x(19), h.x(20), h.x(29), h.sp());
            crate::thread::describe_fault(h);
            let object = h.x(19);
            if object >= crate::mem::WINDOW_LO && object <= crate::mem::WINDOW_HI - 128 {
                for offset in (0..128).step_by(32) {
                    eprintln!("a64sim: fault object {:#x}: {:016x} {:016x} {:016x} {:016x}", object + offset,
                        h.mem.r64(object + offset), h.mem.r64(object + offset + 8),
                        h.mem.r64(object + offset + 16), h.mem.r64(object + offset + 24));
                }
            }
            let mut fp = h.x(29);
            for depth in 0..16 {
                if fp % 16 != 0 || fp < crate::mem::WINDOW_LO || fp > crate::mem::WINDOW_HI - 16 { break; }
                eprintln!("a64sim: frame {depth}: fp={fp:#x} lr={:#x}", h.mem.r64(fp + 8));
                let previous = h.mem.r64(fp);
                if previous <= fp { break; }
                fp = previous;
            }
        }
        crate::report_stats(h);
        bail!("{what}")
    })?;
    linker.func_wrap("a64", "cntpct", |_c: Caller<'_, Host>| -> i64 {
        // CNTVCT_EL0 at the 24 MHz CNTFRQ the translated code reports
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        ((ts.tv_sec as i128 * 1_000_000_000 + ts.tv_nsec as i128) * 24 / 1000) as i64
    })?;
    linker.func_wrap("a64", "vop", |_c: Caller<'_, Host>, op: i32, a: V128, b: V128| -> V128 {
        let (a, b) = (a.as_u128().to_le_bytes(), b.as_u128().to_le_bytes());
        let mut out = [0u8; 16];
        unsafe { ffi::a64wasm_vop(op, a.as_ptr(), b.as_ptr(), out.as_mut_ptr()) };
        V128::from(u128::from_le_bytes(out))
    })?;
    linker.func_wrap("a64", "crc32", |_c: Caller<'_, Host>, op: i32, crc: i32, v: i64| -> i32 {
        unsafe { ffi::a64wasm_crc32(op, crc as u32, v as u64) as i32 }
    })?;
    // ARM soft-float with the guest's FPCR; raised exception flags accumulate in its FPSR
    linker.func_wrap("a64", "fp", |c: Caller<'_, Host>, op: i32, a: i64, b: i64, x: i64| -> i64 {
        let mem = c.data().mem;
        let fpcr = mem.r32(STATE + K_FPCR);
        let mut fpsr = mem.r32(STATE + K_FPSR);
        let r = unsafe { ffi::a64wasm_fp(op as u32, a as u64, b as u64, x as u64, fpcr, &mut fpsr) };
        mem.w32(STATE + K_FPSR, fpsr);
        r as i64
    })?;
    linker.func_wrap("a64", "fpv", |c: Caller<'_, Host>, op: i32, a: V128, b: V128, x: V128| -> V128 {
        let mem = c.data().mem;
        let fpcr = mem.r32(STATE + K_FPCR);
        let mut fpsr = mem.r32(STATE + K_FPSR);
        let (a, b, x) = (a.as_u128().to_le_bytes(), b.as_u128().to_le_bytes(), x.as_u128().to_le_bytes());
        let mut out = [0u8; 16];
        unsafe { ffi::a64wasm_fpv(op as u32, a.as_ptr(), b.as_ptr(), x.as_ptr(), out.as_mut_ptr(), fpcr, &mut fpsr) };
        mem.w32(STATE + K_FPSR, fpsr);
        V128::from(u128::from_le_bytes(out))
    })?;
    // saturating integer NEON; a lane that saturated sets FPSR.QC (bit 27)
    linker.func_wrap("a64", "vint", |c: Caller<'_, Host>, op: i32, a: V128, b: V128| -> V128 {
        let (a, b) = (a.as_u128().to_le_bytes(), b.as_u128().to_le_bytes());
        let mut out = [0u8; 16];
        if unsafe { ffi::a64wasm_vint(op as u32, a.as_ptr(), b.as_ptr(), out.as_mut_ptr()) } != 0 {
            let mem = c.data().mem;
            mem.w32(STATE + K_FPSR, mem.r32(STATE + K_FPSR) | 1 << 27);
        }
        V128::from(u128::from_le_bytes(out))
    })?;
    linker.func_wrap("a64", "svc", |mut c: Caller<'_, Host>, imm: i32| -> Result<()> {
        c.data_mut().stats.svcs += 1;
        if c.data().profile.is_none() { return crate::sys::svc(&mut c, imm as u32); }
        c.data_mut().profile.as_mut().unwrap().host_depth += 1;
        let started = Instant::now();
        let result = crate::sys::svc(&mut c, imm as u32);
        let ns = started.elapsed().as_nanos() as u64;
        let h = c.data_mut();
        let p = h.profile.as_mut().unwrap();
        p.host_depth -= 1;
        if p.host_depth == 0 { h.stats.host_ns += ns; }
        if (imm as usize) < h.sys.thunks.len() {
            if p.calls.len() < h.sys.thunks.len() { p.calls.resize(h.sys.thunks.len(), CallStats::default()); }
            p.calls[imm as usize].count += 1;
            p.calls[imm as usize].ns += ns;
        }
        result
    })?;
    Ok(())
}
