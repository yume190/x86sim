//! A translation depends on its instruction reads, known successor indices, table base, batch settings and
//! translator build. Disk entries and the in-memory cache validate all these inputs, including for executables
//! and private dylibs whose addresses can coincide between processes. A validated batch owns a compiled
//! wasmtime Module for its engine, while every process instantiates it with its own memory and table.
//! A64SIM_MEMORY_CACHE=0 disables sharing for comparisons; A64SIM_CACHE=0 disables both cache layers.
//! Retired build directories are atomically detached and removed in the background, never on guest startup.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use wasmtime::{Engine, Module, Result};

pub struct Translation {
    pub wasm: Vec<u8>,
    pub pcs: Vec<u64>,
    pub guest_insns: u64,
    pub unsupported: Vec<(u64, String)>,
}

/// what the translator saw: instruction words read (None: not readable) and known-block lookups (0: none)
#[derive(Default)]
pub struct Inputs {
    pub reads: HashMap<u64, Option<u32>>,
    pub lookups: HashMap<u64, u32>,
}

pub struct Batch {
    pub translation: Translation,
    inputs: RecordedInputs,
    module: Mutex<Option<Module>>,
}

/// Compact immutable input arrays avoid retaining each translator callback's oversized hash tables.
struct RecordedInputs {
    reads: Box<[(u64, Option<u32>)]>,
    lookups: Box<[(u64, u32)]>,
}

impl From<Inputs> for RecordedInputs {
    fn from(inputs: Inputs) -> Self {
        Self { reads: inputs.reads.into_iter().collect(), lookups: inputs.lookups.into_iter().collect() }
    }
}

impl Batch {
    /// Compilation runs once even when several guest processes reach the same batch concurrently.
    pub fn module(&self, engine: &Engine) -> Result<(Module, bool)> {
        let mut slot = self.module.lock().unwrap();
        if let Some(module) = slot.as_ref().filter(|m| Engine::same(m.engine(), engine)) {
            return Ok((module.clone(), true));
        }
        let module = Module::new(engine, &self.translation.wasm)?;
        *slot = Some(module.clone());
        Ok((module, false))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Source { Fresh, Disk, Memory }

type Variants = Arc<Mutex<Vec<Weak<Batch>>>>;
// The index holds weak references: an exited process or xpcproxy SETEXEC releases batches no live store uses.
static MEMORY: LazyLock<Mutex<HashMap<(u64, u32), Variants>>> = LazyLock::new(Mutex::default);
static SHARE: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("A64SIM_CACHE").as_deref() != Ok("0") && std::env::var("A64SIM_MEMORY_CACHE").as_deref() != Ok("0")
});

pub fn sharing() -> bool { *SHARE }

/// The lookup key is the disk key. Distinct valid inputs at the same key retain separate versions rather than
/// overwriting another process's executable. Only this key's lock spans translation; unrelated batches proceed.
pub fn batch(pc: u64, base: u32, read: impl Fn(u64) -> Option<u32>, known: impl Fn(u64) -> u32,
             create: impl FnOnce() -> Result<(Translation, Inputs)>) -> Result<(Arc<Batch>, Source)> {
    let variants = SHARE.then(|| MEMORY.lock().unwrap().entry((pc, base)).or_default().clone());
    let mut versions = variants.as_ref().map(|slot| slot.lock().unwrap());
    if let Some(versions) = versions.as_mut() {
        versions.retain(|b| b.strong_count() != 0);
        if let Some(batch) = versions.iter().filter_map(Weak::upgrade).find(|b| valid(&b.inputs, &read, &known)) {
            return Ok((batch, Source::Memory));
        }
    }
    let (translation, inputs, source) = if let Some((t, inputs)) = load(pc, base, &read, &known) {
        (t, inputs, Source::Disk)
    } else {
        let (t, inputs) = create()?;
        if let Err(e) = save(pc, base, &inputs, &t) { eprintln!("a64sim: translation cache: {e}"); }
        (t, inputs.into(), Source::Fresh)
    };
    let batch = Arc::new(Batch { translation, inputs, module: Mutex::new(None) });
    if let Some(versions) = versions.as_mut() { versions.push(Arc::downgrade(&batch)); }
    Ok((batch, source))
}

fn valid(inputs: &RecordedInputs, read: &impl Fn(u64) -> Option<u32>, known: &impl Fn(u64) -> u32) -> bool {
    inputs.reads.iter().all(|&(pc, word)| read(pc) == word)
        && inputs.lookups.iter().all(|&(pc, index)| known(pc) == index)
}

const MAGIC: &[u8; 8] = b"A64XLAT1";

static DIR: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    let top = crate::CACHE_ROOT.as_ref()?.join("translations");
    let fusion = if std::env::var("A64WASM_BLOCK_FUSION").as_deref() == Ok("1") { "-fusion" } else { "" };
    let build = directory(&top, env!("A64WASM_BUILD_ID"))?;
    let dir = build.join(format!("{}-{}{}", crate::vm::BATCH_BLOCKS, crate::vm::CHECKED, fusion));
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
});

fn directory(top: &std::path::Path, name: &str) -> Option<PathBuf> {
    let dir = top.join(name);
    std::fs::create_dir_all(&dir).ok()?;
    let mut retired = Vec::new();
    if let Ok(entries) = std::fs::read_dir(top) {
        for entry in entries.flatten() {
            let old = entry.file_name();
            if old == name || old.to_string_lossy().starts_with(".stale-") { continue; }
            let stale = top.join(format!(".stale-{}-{}", old.to_string_lossy(), std::process::id()));
            // Competing processes may all see the old directory; only the successful renamer retires it.
            if std::fs::rename(entry.path(), &stale).is_ok() { retired.push(stale); }
        }
    }
    if !retired.is_empty() {
        // Cleanup failure leaves an isolated stale directory and cannot hold up a new guest.
        let _ = std::thread::Builder::new().name("a64sim-cache-gc".into()).spawn(move || {
            for stale in retired { let _ = std::fs::remove_dir_all(stale); }
        });
    }
    Some(dir)
}

pub fn enabled() -> bool {
    *SHARE || DIR.is_some()
}

fn path(pc: u64, base: u32) -> Option<PathBuf> {
    Some(DIR.as_ref()?.join(format!("{pc:x}-{base:x}")))
}

struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

/// the cached translation of the batch at pc for this table base, if what it was made from is unchanged
fn load(pc: u64, base: u32, read: impl Fn(u64) -> Option<u32>, known: impl Fn(u64) -> u32) -> Option<(Translation, RecordedInputs)> {
    let bytes = std::fs::read(path(pc, base)?).ok()?;
    let mut r = Reader(&bytes);
    if r.take(MAGIC.len())? != MAGIC {
        return None;
    }
    // Disk inputs are already deduplicated. Rebuilding callback hash tables only to freeze them again costs
    // allocations and hashing on every miss in the in-memory cache.
    let count = r.u32()? as usize;
    if count > r.0.len() / 13 { return None; }
    let mut reads = Vec::with_capacity(count);
    for _ in 0..count {
        let (a, ok, w) = (r.u64()?, r.u8()?, r.u32()?);
        if read(a) != (ok != 0).then_some(w) {
            return None;
        }
        reads.push((a, (ok != 0).then_some(w)));
    }
    let count = r.u32()? as usize;
    if count > r.0.len() / 12 { return None; }
    let mut lookups = Vec::with_capacity(count);
    for _ in 0..count {
        let (p, k) = (r.u64()?, r.u32()?);
        if known(p) != k {
            return None;
        }
        lookups.push((p, k));
    }
    let guest_insns = r.u64()?;
    let pcs = (0..r.u32()?).map(|_| r.u64()).collect::<Option<Vec<_>>>()?;
    let mut unsupported = Vec::new();
    for _ in 0..r.u32()? {
        let p = r.u64()?;
        let n = r.u32()? as usize;
        unsupported.push((p, String::from_utf8(r.take(n)?.to_vec()).ok()?));
    }
    let n = r.u32()? as usize;
    let wasm = r.take(n)?.to_vec();
    Some((Translation { wasm, pcs, guest_insns, unsupported }, RecordedInputs { reads: reads.into_boxed_slice(), lookups: lookups.into_boxed_slice() }))
}

/// stores a translation and what it was made from (written to a temporary file, then renamed into place)
fn save(pc: u64, base: u32, seen: &Inputs, t: &Translation) -> std::io::Result<()> {
    let Some(p) = path(pc, base) else { return Ok(()) };
    let mut b = Vec::with_capacity(t.wasm.len() + 13 * seen.reads.len() + 64);
    b.extend_from_slice(MAGIC);
    b.extend_from_slice(&(seen.reads.len() as u32).to_le_bytes());
    for (&a, &w) in &seen.reads {
        b.extend_from_slice(&a.to_le_bytes());
        b.push(w.is_some() as u8);
        b.extend_from_slice(&w.unwrap_or(0).to_le_bytes());
    }
    b.extend_from_slice(&(seen.lookups.len() as u32).to_le_bytes());
    for (&pc, &k) in &seen.lookups {
        b.extend_from_slice(&pc.to_le_bytes());
        b.extend_from_slice(&k.to_le_bytes());
    }
    b.extend_from_slice(&t.guest_insns.to_le_bytes());
    b.extend_from_slice(&(t.pcs.len() as u32).to_le_bytes());
    for pc in &t.pcs {
        b.extend_from_slice(&pc.to_le_bytes());
    }
    b.extend_from_slice(&(t.unsupported.len() as u32).to_le_bytes());
    for (pc, op) in &t.unsupported {
        b.extend_from_slice(&pc.to_le_bytes());
        b.extend_from_slice(&(op.len() as u32).to_le_bytes());
        b.extend_from_slice(op.as_bytes());
    }
    b.extend_from_slice(&(t.wasm.len() as u32).to_le_bytes());
    b.extend_from_slice(&t.wasm);
    // Threads in different guest processes share the host PID: each writer needs its own temporary name.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = p.with_extension(format!("{}.{serial}.tmp", std::process::id()));
    std::fs::write(&tmp, &b)?;
    std::fs::rename(&tmp, &p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::{AtomicUsize, Ordering}, Barrier};

    fn translation(pc: u64, word: u32, successor: u32) -> (Translation, Inputs) {
        let mut inputs = Inputs::default();
        inputs.reads.insert(pc, Some(word));
        inputs.lookups.insert(pc + 4, successor);
        (Translation { wasm: b"\0asm\x01\0\0\0".to_vec(), pcs: vec![pc], guest_insns: 1, unsupported: Vec::new() }, inputs)
    }

    fn key() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64
    }

    #[test]
    fn same_address_keeps_distinct_code_and_successor_versions() {
        let pc = key();
        let get = |word, successor| batch(pc, 17, |_| Some(word), |_| successor, || Ok(translation(pc, word, successor))).unwrap().0;
        let first = get(0xd65f03c0, 0);
        let other_code = get(0xd503201f, 0);
        let other_successor = get(0xd65f03c0, 42);
        assert!(!Arc::ptr_eq(&first, &other_code));
        assert!(!Arc::ptr_eq(&first, &other_successor));
        assert!(Arc::ptr_eq(&first, &get(0xd65f03c0, 0)));
        if let Some(p) = path(pc, 17) { let _ = std::fs::remove_file(p); }
    }

    #[test]
    fn concurrent_processes_translate_and_compile_once() {
        let pc = key();
        let engine = Engine::default();
        let barrier = Barrier::new(4);
        let translations = AtomicUsize::new(0);
        let compilations = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4).map(|_| scope.spawn(|| {
                barrier.wait();
                let (batch, _) = batch(pc, 18, |_| Some(1), |_| 0, || {
                    translations.fetch_add(1, Ordering::Relaxed);
                    Ok(translation(pc, 1, 0))
                }).unwrap();
                let (_, cached) = batch.module(&engine).unwrap();
                if !cached { compilations.fetch_add(1, Ordering::Relaxed); }
                barrier.wait(); // keep the first caller's batch alive until every process has acquired it
            })).collect();
            for worker in workers { worker.join().unwrap(); }
        });
        assert_eq!(translations.load(Ordering::Relaxed), 1);
        assert_eq!(compilations.load(Ordering::Relaxed), 1);
        if let Some(p) = path(pc, 18) { let _ = std::fs::remove_file(p); }
    }

    #[test]
    fn compiled_modules_never_cross_engines() {
        let (translation, inputs) = translation(0x100000000, 1, 0);
        let batch = Batch { translation, inputs: inputs.into(), module: Mutex::new(None) };
        let first = Engine::default();
        let second = Engine::default();
        assert!(!batch.module(&first).unwrap().1);
        assert!(batch.module(&first).unwrap().1);
        let (module, cached) = batch.module(&second).unwrap();
        assert!(!cached);
        assert!(Engine::same(module.engine(), &second));
    }

    #[test]
    fn concurrent_cache_initialization_detaches_old_builds() {
        let top = std::env::temp_dir().join(format!("a64sim-cache-{}-{}", std::process::id(), key()));
        let old = top.join("old-build");
        let current = top.join("current-build");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("batch"), b"stale").unwrap();
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join("batch"), b"live").unwrap();
        let barrier = Barrier::new(8);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8).map(|_| scope.spawn(|| {
                barrier.wait();
                assert_eq!(directory(&top, "current-build"), Some(current.clone()));
                assert_eq!(std::fs::read(current.join("batch")).unwrap(), b"live");
            })).collect();
            for worker in workers { worker.join().unwrap(); }
        });
        assert!(!old.exists());
        assert_eq!(std::fs::read(current.join("batch")).unwrap(), b"live");
        let _ = std::fs::remove_dir_all(top);
    }

    #[test]
    fn disk_round_trip_preserves_unreadable_words_and_successor_indices() {
        let pc = key();
        let (translation, mut inputs) = translation(pc, 0xd65f03c0, 7);
        inputs.reads.insert(pc + 8, None);
        save(pc, 19, &inputs, &translation).unwrap();
        let read = |a| if a == pc { Some(0xd65f03c0) } else { None };
        let (loaded, recorded) = load(pc, 19, read, |_| 7).unwrap();
        assert_eq!(loaded.wasm, translation.wasm);
        assert_eq!(loaded.pcs, translation.pcs);
        assert!(valid(&recorded, &read, &|_| 7));
        assert!(load(pc, 19, |_| Some(0), |_| 7).is_none());
        assert!(load(pc, 19, read, |_| 42).is_none());
        if let Some(p) = path(pc, 19) { let _ = std::fs::remove_file(p); }
    }
}
