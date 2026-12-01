//! A translation depends only on its instruction reads, batch settings and translator build (the wasm has no table
//! position or other batches' indices in it), so one translation and one compiled module serve every process and
//! run. Disk entries and the in-memory cache validate the reads, including for executables and private dylibs whose
//! addresses can coincide between processes. A validated batch owns a compiled wasmtime Module for its engine, while
//! every process instantiates it with its own memory, table and table base. Serialized modules live beside translations;
//! each translation records its wasm digest once at save, so disk hits mmap the matching module without hashing or
//! compression. Incompatible modules are recompiled and atomically replaced, never modified under a live mmap.
//! A64SIM_MODULE_CACHE=0 disables compiled-module disk storage; A64SIM_MEMORY_CACHE=0 disables in-memory sharing;
//! A64SIM_CACHE=0 disables all cache layers. Retired build directories are detached and removed in the background.

use std::collections::HashMap;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use wasmtime::{Engine, Module, Result};

pub struct Translation {
    pub wasm: Vec<u8>,
    pub pcs: Vec<u64>,
    pub guest_insns: u64,
    pub unsupported: Vec<(u64, String)>,
}

/// what the translator saw: instruction words read (None: not readable)
#[derive(Default)]
pub struct Inputs {
    pub reads: HashMap<u64, Option<u32>>,
}

pub struct Batch {
    pub translation: Translation,
    inputs: RecordedInputs,
    compiled: Option<PathBuf>,
    module: Mutex<Option<Module>>,
}

/// A compact immutable input array avoids retaining each translator callback's oversized hash table.
struct RecordedInputs {
    reads: Box<[(u64, Option<u32>)]>,
}

impl From<Inputs> for RecordedInputs {
    fn from(inputs: Inputs) -> Self {
        Self { reads: inputs.reads.into_iter().collect() }
    }
}

impl Batch {
    /// Compilation runs once even when several guest processes reach the same batch concurrently.
    pub fn module(&self, engine: &Engine) -> Result<(Module, bool)> {
        let mut slot = self.module.lock().unwrap();
        if let Some(module) = slot.as_ref().filter(|m| Engine::same(m.engine(), engine)) {
            return Ok((module.clone(), true));
        }
        // SAFETY: these private cache files contain only Module::serialize output for the wasm digest recorded in
        // the translation. Writers replace files by rename, preserving the inode of every live mmap.
        let module = self.compiled.as_ref().and_then(|p| unsafe { Module::deserialize_file(engine, p).ok() });
        let module = match module {
            Some(module) => module,
            None => {
                let module = Module::new(engine, &self.translation.wasm)?;
                if let Some(p) = &self.compiled {
                    let saved = module.serialize().and_then(|bytes| Ok(atomic_write(p, &bytes)?));
                    if let Err(e) = saved { eprintln!("a64sim: compiled module cache: {e}"); }
                }
                module
            }
        };
        *slot = Some(module.clone());
        Ok((module, false))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Source { Fresh, Disk, Memory }

type Variants = Arc<Mutex<Vec<Weak<Batch>>>>;
// The index holds weak references: an exited process or xpcproxy SETEXEC releases batches no live store uses.
static MEMORY: LazyLock<Mutex<HashMap<u64, Variants>>> = LazyLock::new(Mutex::default);
static SHARE: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("A64SIM_CACHE").as_deref() != Ok("0") && std::env::var("A64SIM_MEMORY_CACHE").as_deref() != Ok("0")
});

pub fn sharing() -> bool { *SHARE }

/// The lookup key is the disk key. Distinct valid inputs at the same key retain separate versions rather than
/// overwriting another process's executable. Only this key's lock spans translation; unrelated batches proceed.
pub fn batch(pc: u64, read: impl Fn(u64) -> Option<u32>,
             create: impl FnOnce() -> Result<(Translation, Inputs)>) -> Result<(Arc<Batch>, Source)> {
    let variants = SHARE.then(|| MEMORY.lock().unwrap().entry(pc).or_default().clone());
    let mut versions = variants.as_ref().map(|slot| slot.lock().unwrap());
    if let Some(versions) = versions.as_mut() {
        versions.retain(|b| b.strong_count() != 0);
        if let Some(batch) = versions.iter().filter_map(Weak::upgrade).find(|b| valid(&b.inputs, &read)) {
            return Ok((batch, Source::Memory));
        }
    }
    let (translation, inputs, compiled, source) = if let Some((t, inputs, compiled)) = load(pc, &read) {
        (t, inputs, compiled, Source::Disk)
    } else {
        let (t, inputs) = create()?;
        let compiled = match save(pc, &inputs, &t) {
            Ok(compiled) => {
                if DIR.is_some() { ON_DISK.lock().unwrap().insert(pc); }
                compiled
            }
            Err(e) => { eprintln!("a64sim: translation cache: {e}"); None }
        };
        (t, inputs.into(), compiled, Source::Fresh)
    };
    let batch = Arc::new(Batch { translation, inputs, compiled, module: Mutex::new(None) });
    if let Some(versions) = versions.as_mut() { versions.push(Arc::downgrade(&batch)); }
    Ok((batch, source))
}

/// Whether a translation of the batch at pc exists already (in a live process or on disk), so running the block in
/// the interpreter first would only delay code that is ready. The disk index is the directory's names, read once.
pub fn cached(pc: u64) -> bool {
    if SHARE.then(|| MEMORY.lock().unwrap().get(&pc).cloned()).flatten()
        .is_some_and(|v| v.lock().unwrap().iter().any(|b| b.strong_count() != 0)) {
        return true;
    }
    ON_DISK.lock().unwrap().contains(&pc)
}

static ON_DISK: LazyLock<Mutex<std::collections::HashSet<u64>>> = LazyLock::new(|| {
    let names = DIR.as_ref().and_then(|d| std::fs::read_dir(d).ok());
    Mutex::new(names.into_iter().flatten().flatten()
        .filter_map(|e| u64::from_str_radix(e.file_name().to_str()?, 16).ok()).collect())
});

fn valid(inputs: &RecordedInputs, read: &impl Fn(u64) -> Option<u32>) -> bool {
    inputs.reads.iter().all(|&(pc, word)| read(pc) == word)
}

const MAGIC: &[u8; 8] = b"A64XLAT3";

static MODULE_STORE: LazyLock<bool> = LazyLock::new(|| std::env::var("A64SIM_MODULE_CACHE").as_deref() != Ok("0"));

fn compiled_path(digest: &[u8]) -> Option<PathBuf> {
    if !*MODULE_STORE { return None; }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = String::with_capacity(69);
    for &b in digest {
        name.push(HEX[(b >> 4) as usize] as char);
        name.push(HEX[(b & 15) as usize] as char);
    }
    name.push_str(".cmod");
    Some(DIR.as_ref()?.join(name))
}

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

fn path(pc: u64) -> Option<PathBuf> {
    Some(DIR.as_ref()?.join(format!("{pc:x}")))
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

/// the cached translation of the batch at pc, if the code it was made from is unchanged
fn load(pc: u64, read: impl Fn(u64) -> Option<u32>) -> Option<(Translation, RecordedInputs, Option<PathBuf>)> {
    let bytes = std::fs::read(path(pc)?).ok()?;
    let mut r = Reader(&bytes);
    if r.take(MAGIC.len())? != MAGIC {
        return None;
    }
    let compiled = compiled_path(r.take(32)?);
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
    Some((Translation { wasm, pcs, guest_insns, unsupported }, RecordedInputs { reads: reads.into_boxed_slice() }, compiled))
}

/// stores a translation and what it was made from (written to a temporary file, then renamed into place)
fn save(pc: u64, seen: &Inputs, t: &Translation) -> std::io::Result<Option<PathBuf>> {
    let Some(p) = path(pc) else { return Ok(None) };
    // Hash only when saving a new translation, never when loading or deserializing a disk hit. Content-derived
    // names keep a live batch paired with its own module even when another executable overwrites the same pc.
    let digest = Sha256::digest(&t.wasm);
    let mut b = Vec::with_capacity(t.wasm.len() + 13 * seen.reads.len() + 96);
    b.extend_from_slice(MAGIC);
    b.extend_from_slice(&digest);
    b.extend_from_slice(&(seen.reads.len() as u32).to_le_bytes());
    for (&a, &w) in &seen.reads {
        b.extend_from_slice(&a.to_le_bytes());
        b.push(w.is_some() as u8);
        b.extend_from_slice(&w.unwrap_or(0).to_le_bytes());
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
    atomic_write(&p, &b)?;
    Ok(compiled_path(&digest))
}

/// Rename preserves existing mmaps and readers see either complete version. Failed writes leave no temporary file.
fn atomic_write(p: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    // Threads in different guest processes share the host PID: each writer needs its own temporary name.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = p.with_extension(format!("{}.{serial}.tmp", std::process::id()));
    let result = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, p));
    if result.is_err() { let _ = std::fs::remove_file(tmp); }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::{AtomicUsize, Ordering}, Barrier};

    fn translation(pc: u64, word: u32) -> (Translation, Inputs) {
        let mut inputs = Inputs::default();
        inputs.reads.insert(pc, Some(word));
        (Translation { wasm: b"\0asm\x01\0\0\0".to_vec(), pcs: vec![pc], guest_insns: 1, unsupported: Vec::new() }, inputs)
    }

    fn key() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64
    }

    #[test]
    fn same_address_keeps_distinct_code_versions() {
        let pc = key();
        let get = |word| batch(pc, |_| Some(word), || Ok(translation(pc, word))).unwrap().0;
        let first = get(0xd65f03c0);
        let other_code = get(0xd503201f);
        assert!(!Arc::ptr_eq(&first, &other_code));
        assert!(Arc::ptr_eq(&first, &get(0xd65f03c0)));
        if let Some(p) = path(pc) { let _ = std::fs::remove_file(p); }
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
                let (batch, _) = batch(pc, |_| Some(1), || {
                    translations.fetch_add(1, Ordering::Relaxed);
                    Ok(translation(pc, 1))
                }).unwrap();
                let (_, cached) = batch.module(&engine).unwrap();
                if !cached { compilations.fetch_add(1, Ordering::Relaxed); }
                barrier.wait(); // keep the first caller's batch alive until every process has acquired it
            })).collect();
            for worker in workers { worker.join().unwrap(); }
        });
        assert_eq!(translations.load(Ordering::Relaxed), 1);
        assert_eq!(compilations.load(Ordering::Relaxed), 1);
        if let Some(p) = path(pc) { let _ = std::fs::remove_file(p); }
    }

    #[test]
    fn compiled_modules_never_cross_engines() {
        let (translation, inputs) = translation(0x100000000, 1);
        let batch = Batch { translation, inputs: inputs.into(), compiled: None, module: Mutex::new(None) };
        let first = Engine::default();
        let second = Engine::default();
        assert!(!batch.module(&first).unwrap().1);
        assert!(batch.module(&first).unwrap().1);
        let (module, cached) = batch.module(&second).unwrap();
        assert!(!cached);
        assert!(Engine::same(module.engine(), &second));
    }

    #[test]
    fn disk_modules_reload_and_replace_incompatible_engines() {
        let pc = key();
        let compiled = path(pc).unwrap().with_extension("test.cmod");
        let make = || {
            let (translation, inputs) = translation(pc, 1);
            Batch { translation, inputs: inputs.into(), compiled: Some(compiled.clone()), module: Mutex::new(None) }
        };
        let first = Engine::default();
        let batch = make();
        let (module, _) = batch.module(&first).unwrap();
        assert_eq!(std::fs::read(&compiled).unwrap(), module.serialize().unwrap());
        let modified = std::fs::metadata(&compiled).unwrap().modified().unwrap();
        let reloaded = make();
        let (mapped, _) = reloaded.module(&first).unwrap();
        assert_eq!(std::fs::metadata(&compiled).unwrap().modified().unwrap(), modified);

        let mut config = wasmtime::Config::new();
        config.consume_fuel(true);
        let incompatible = Engine::new(&config).unwrap();
        assert!(unsafe { Module::deserialize_file(&incompatible, &compiled) }.is_err());
        let replacement = make();
        replacement.module(&incompatible).unwrap();
        assert!(unsafe { Module::deserialize_file(&incompatible, &compiled) }.is_ok());
        assert!(unsafe { Module::deserialize_file(&first, &compiled) }.is_err());
        // Replacing the directory entry must not invalidate the original mmap or compiled module.
        let mut store = wasmtime::Store::new(&first, ());
        wasmtime::Instance::new(&mut store, &mapped, &[]).unwrap();
        let _ = std::fs::remove_file(compiled);
    }

    #[test]
    fn overwritten_pc_retains_translation_module_identity() {
        let pc = key();
        let (first, inputs) = translation(pc, 1);
        let original = save(pc, &inputs, &first).unwrap();
        let mut second = translation(pc, 2).0;
        second.wasm.extend_from_slice(b"\0\x02\x01x"); // an empty custom section named x
        let replacement = save(pc, &inputs, &second).unwrap();
        assert_ne!(original, replacement);
        let (loaded, _, compiled) = load(pc, |_| Some(1)).unwrap();
        assert_eq!(loaded.wasm, second.wasm);
        assert_eq!(compiled, replacement);
        assert_eq!(original, compiled_path(&Sha256::digest(&first.wasm)));
        if let Some(p) = path(pc) { let _ = std::fs::remove_file(p); }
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
    fn disk_round_trip_preserves_unreadable_words() {
        let pc = key();
        let (translation, mut inputs) = translation(pc, 0xd65f03c0);
        inputs.reads.insert(pc + 8, None);
        save(pc, &inputs, &translation).unwrap();
        let read = |a| if a == pc { Some(0xd65f03c0) } else { None };
        let (loaded, recorded, _) = load(pc, read).unwrap();
        assert_eq!(loaded.wasm, translation.wasm);
        assert_eq!(loaded.pcs, translation.pcs);
        assert!(valid(&recorded, &read));
        assert!(load(pc, |_| Some(0)).is_none());
        if let Some(p) = path(pc) { let _ = std::fs::remove_file(p); }
    }
}
