//! Dyld launch snapshots. dyld_sim maps, fixes up and binds a process's whole image closure before any initializer
//! runs: SpringBoard's ~1,430 images take 52 s of guest time (4 s natively), and it is the same work at every launch
//! of the same executable with the same arguments, environment and files. dyld_sim keeps no launch closure, so a64sim
//! keeps one of its own: at dyld's notifyMonitorOfDyldBeforeInitializers helper (everything bound, no initializer run
//! yet) the process is still a single thread with no open descriptors and no Mach rights beyond those every task
//! starts with, and its whole state is guest memory plus the CpuState. That is saved under a key of the launch's
//! inputs: the VM map, how the host backs each range (a private mapping of a file at an offset, or anonymous memory)
//! and the pages that differ from that backing. The next launch with the same key restores it and resumes dyld where
//! the helper returns, so initializers and main run as usual.
//!
//! The key covers a64sim itself (its executable's size and modification time), the executable, dyld_sim, the stub
//! dylibs and every string of the KernelArgs (argv, environment, apple). A snapshot also records every file it maps
//! (size, modification time, inode) and is ignored when one changed. A process that is not in that state at the helper
//! (more threads, an open descriptor, a shared mapping, a new port name) records nothing. A64SIM_DYLD_SNAPSHOT=0
//! disables both recording and restoring; snapshots live in <cache>/dyld-snapshots.

use crate::mem::{self, Mem, Region};
use crate::vm::{self, Host};
use sha2::{Digest, Sha256};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use wasmtime::*;

const MAGIC: &[u8; 8] = b"A64DSN02";
/// The commpage (0xF_FFFF_C000) and everything below the window are set up for each process and never saved.
const SCOPE: std::ops::Range<u64> = mem::WINDOW_LO..0xF_FFFF_C000;
/// the port name a task's first new port would get from new_port_at (sys.rs): unchanged means none was handed out
pub const FIRST_PORT: u64 = 0x1003;
/// Environment variables launchd_sim and FrontBoard set anew at every boot or launch (boot time, launchd's pid, an
/// app instance's random tag) that dyld does not read: the key takes only their size (proc.rs), and a restored process
/// gets this launch's values written over the saved strings.
pub const VOLATILE_ENV: &[&str] = &["SIMULATOR_BOOT_TIME", "XPC_SIMULATOR_HOLDING_TANK_HACK", "XPC_SERVICE_NAME"];

/// <sys/mman.h> mincore flags (libc has only some of them)
const MINCORE_INCORE: i32 = 0x1;
const MINCORE_PAGED_OUT: i32 = 0x20;

fn enabled() -> bool {
    std::env::var("A64SIM_DYLD_SNAPSHOT").as_deref() != Ok("0")
}

/// where the snapshot of a launch with these inputs lives (None: snapshots off or no cache)
pub fn path(exe: &str, words: &[&str]) -> Option<PathBuf> {
    if !enabled() { return None; }
    let dir = crate::CACHE_ROOT.as_ref()?.join("dyld-snapshots");
    let mut key = Sha256::new();
    key.update(MAGIC);
    for file in [std::env::current_exe().ok()?.to_string_lossy().into_owned(), exe.to_string()] {
        let m = std::fs::metadata(&file).ok()?;
        for v in [m.len(), m.mtime() as u64, m.mtime_nsec() as u64, m.ino()] { key.update(v.to_le_bytes()); }
    }
    for w in words {
        key.update((w.len() as u64).to_le_bytes());
        key.update(w.as_bytes());
    }
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(format!("{:x}.snap", key.finalize())))
}

struct FileRef {
    path: String,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ino: u64,
}

impl FileRef {
    fn of(path: &str) -> Option<FileRef> {
        let m = std::fs::metadata(path).ok()?;
        Some(FileRef { path: path.to_string(), len: m.len(), mtime: m.mtime(), mtime_nsec: m.mtime_nsec(), ino: m.ino() })
    }
    fn current(&self) -> bool {
        FileRef::of(&self.path).is_some_and(|now| now.len == self.len && now.mtime == self.mtime
            && now.mtime_nsec == self.mtime_nsec && now.ino == self.ino)
    }
}

/// a run of guest memory the host backs one way: a private mapping of a file at an offset, or anonymous memory
struct Chunk {
    start: u64,
    len: u64,
    file: Option<(FileRef, u64)>,
}

pub struct Snapshot {
    state: Vec<u8>,
    next: u64,
    regions: Vec<(u64, Region)>,
    chunks: Vec<Chunk>,
    pages: Vec<(u64, Vec<u8>)>,
}

// ---- recording ------------------------------------------------------------------------------------------------------

/// The host VM entries over the guest region at `start`: their guest ranges and, for file mappings, the file and the
/// file offset of the range's first byte. That offset comes from the guest region (mmap's or map_image's): the host
/// reports the offset within its top object, which is a private copy once a page was written.
fn host_chunks(m: Mem, start: u64, region: &Region) -> Vec<(u64, u64, Option<(String, u64)>)> {
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_vm_region(task: u32, address: *mut u64, size: *mut u64, flavor: i32, info: *mut u32, count: *mut u32,
                          object: *mut u32) -> i32;
    }
    const VM_REGION_BASIC_INFO_64: i32 = 9;
    let mut out = Vec::new();
    let mut a = start;
    while a < region.end {
        let host = m.ptr(a) as u64;
        let (mut at, mut size, mut object) = (host, 0u64, 0u32);
        let mut info = [0u32; 9];  // vm_region_basic_info_64: only the extent is used
        let mut count = info.len() as u32;
        let kr = unsafe { mach_vm_region(mach_task_self_, &mut at, &mut size, VM_REGION_BASIC_INFO_64,
                                         info.as_mut_ptr(), &mut count, &mut object) };
        if kr != 0 || at > host {
            // nothing mapped at a: anonymous up to the next entry
            let next = if kr != 0 { region.end } else { region.end.min(a + (at - host)) };
            out.push((a, next, None));
            a = next;
            continue;
        }
        let b = region.end.min(a + (at + size - host));
        let file = if region.external_pager { vnode_path(host, at) } else { None };
        out.push((a, b, file.map(|path| (path, region.offset + (a - start)))));
        a = b;
    }
    out
}

/// The file behind the host VM entry starting at `entry` that contains `host`, if it is a file mapping.
/// proc_regionfilename cannot tell: it skips to the next file-backed entry when the one at the address is anonymous.
fn vnode_path(host: u64, entry: u64) -> Option<String> {
    // PROC_PIDREGIONPATHINFO: struct proc_regionwithpathinfo, a proc_regioninfo (pri_address at 80, 96 bytes) and
    // a vnode_info_path whose path is empty for anonymous memory
    const PROC_PIDREGIONPATHINFO: i32 = 8;
    const REGIONINFO: usize = 96;
    let size = REGIONINFO + std::mem::size_of::<libc::vnode_info_path>();
    let mut buf = vec![0u8; size];
    let n = unsafe { libc::proc_pidinfo(libc::getpid(), PROC_PIDREGIONPATHINFO, host, buf.as_mut_ptr().cast(), size as i32) };
    if n as usize != size { return None; }
    let address = u64::from_le_bytes(buf[80..88].try_into().unwrap());
    if address != entry { return None; }
    let path = &buf[REGIONINFO + std::mem::offset_of!(libc::vnode_info_path, vip_path)..];
    let len = path.iter().position(|&b| b == 0).unwrap_or(path.len());
    (len > 0).then(|| String::from_utf8_lossy(&path[..len]).into_owned())
}

/// Saves the process at dyld's "before initializers" helper to `to`, if it is in a state a snapshot can hold.
pub fn record(h: &Host, to: &Path) {
    let s = &h.sys;
    let open = (3..4096).any(|g| s.fds.host(g) >= 0);
    let regions: Vec<(u64, Region)> = s.arena.regions.entries().into_iter()
        .filter(|(start, _)| SCOPE.contains(start)).collect();
    let shared = regions.iter().any(|(_, r)| r.share_mode == 4);
    if s.th.list.len() != 1 || open || shared || s.next_port != FIRST_PORT {
        if s.trace {
            eprintln!("a64sim: pid {}: no dyld snapshot (threads {}, open fds {open}, shared mappings {shared}, ports {:#x})",
                      s.task, s.th.list.len(), s.next_port);
        }
        return;
    }
    let started = std::time::Instant::now();
    let m = h.mem;
    let page = mem::PAGE as usize;
    let (mut chunks, mut pages) = (Vec::new(), Vec::new());
    let mut baseline = vec![0u8; page];
    for &(start, region) in &regions {
        for (a, b, file) in host_chunks(m, start, &region) {
            let file = file.and_then(|(path, offset)| Some((FileRef::of(&path)?, offset)));
            let source = file.as_ref().and_then(|(f, _)| std::fs::File::open(&f.path).ok());
            let file = if source.is_some() { file } else { None };
            let len = (b - a) as usize;
            let mut resident = vec![0 as libc::c_char; len.div_ceil(page)];
            if unsafe { libc::mincore(m.ptr(a).cast(), len, resident.as_mut_ptr()) } != 0 { return; }
            for (k, flags) in resident.iter().enumerate() {
                // resident or paged out: the only pages that can differ from the file or from zero
                if *flags as i32 & (MINCORE_INCORE | MINCORE_PAGED_OUT) == 0 { continue; }
                let at = a + (k * page) as u64;
                let data = m.bytes(at, page);
                baseline.fill(0);
                if let (Some(src), Some((_, offset))) = (&source, &file) {
                    let mut got = 0;
                    while got < page {
                        match src.read_at(&mut baseline[got..], offset + (k * page + got) as u64) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => got += n,
                        }
                    }
                }
                if data != &baseline[..] { pages.push((at, data.to_vec())); }
            }
            chunks.push(Chunk { start: a, len: b - a, file });
        }
    }
    let snapshot = Snapshot { state: m.bytes(vm::STATE, vm::STATE_SIZE).to_vec(), next: s.arena.next, regions, chunks, pages };
    let bytes = encode(&snapshot);
    let tmp = to.with_extension(format!("tmp.{}.{}", std::process::id(), s.task));
    if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, to).is_ok() {
        if s.trace || std::env::var_os("A64SIM_PROFILE").is_some() {
            eprintln!("a64sim: pid {}: dyld snapshot saved: {} regions, {} mappings, {} pages ({} KB) in {:.1} ms",
                      s.task, snapshot.regions.len(), snapshot.chunks.len(), snapshot.pages.len(), bytes.len() >> 10,
                      started.elapsed().as_secs_f64() * 1e3);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
    if let Some(dir) = to.parent() { prune(dir); }
}

/// Keeps the snapshot directory under A64SIM_DYLD_SNAPSHOT_MB (default 2048) by removing the least recently used
/// snapshots (load touches what it restores). Snapshots of an older a64sim or runtime are never used again and age out
/// this way; so do launches whose inputs differ every time.
fn prune(dir: &Path) {
    let limit = std::env::var("A64SIM_DYLD_SNAPSHOT_MB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(2048) << 20;
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = entries.flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "snap"))
        .filter_map(|e| { let m = e.metadata().ok()?; Some((m.modified().ok()?, m.len(), e.path())) })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort();
    for (_, len, path) in files {
        if total <= limit { break; }
        if std::fs::remove_file(&path).is_ok() { total -= len; }
    }
}

// ---- restoring ------------------------------------------------------------------------------------------------------

/// the snapshot at `path`, if there is one whose files are all unchanged
pub fn load(path: &Path) -> Option<Snapshot> {
    let bytes = std::fs::read(path).ok()?;
    let snapshot = decode(&bytes);
    let valid = snapshot.as_ref().is_some_and(|s| s.chunks.iter().all(|c| c.file.as_ref().is_none_or(|(f, _)| f.current())));
    if !valid {
        let _ = std::fs::remove_file(path);
        return None;
    }
    // the modification time is the last use (prune)
    let _ = std::fs::File::options().write(true).open(path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
    snapshot
}

/// Replaces the process's window with the snapshot's mappings and contents and its CpuState with the saved one,
/// positioned where dyld's helper call returns, and returns the CpuState it replaced: the caller resumes the guest
/// (vm::resume_guest), which puts that back when dyld returns, as call_guest would.
pub fn apply(store: &mut Store<Host>, snapshot: &Snapshot) -> Result<Vec<u8>> {
    let h = store.data_mut();
    let m = h.mem;
    let before = m.bytes(vm::STATE, vm::STATE_SIZE).to_vec();
    m.zero_map(SCOPE.start, SCOPE.end - SCOPE.start);
    for chunk in &snapshot.chunks {
        if let Some((f, offset)) = &chunk.file {
            let file = std::fs::File::open(&f.path).map_err(|e| format_err!("dyld snapshot: {}: {e}", f.path))?;
            use std::os::fd::AsRawFd;
            if !m.map_file(chunk.start, chunk.len, file.as_raw_fd(), *offset) {
                bail!("dyld snapshot: cannot map {} at {:#x}", f.path, chunk.start);
            }
        }
    }
    let regions = &mut h.sys.arena.regions;
    regions.unmap(SCOPE.start, SCOPE.end - SCOPE.start);
    // this task's anonymous objects get fresh names, one per saved object; file objects keep (device, inode)
    let mut objects = std::collections::HashMap::new();
    for &(start, mut region) in &snapshot.regions {
        if region.object >> 127 != 0 {
            region.object = *objects.entry(region.object).or_insert_with(|| regions.fresh_object());
        }
        regions.map(start, region.end - start, region);
    }
    for (at, data) in &snapshot.pages {
        m.write(*at, data);
    }
    h.sys.arena.next = snapshot.next;
    m.write(vm::STATE, &snapshot.state);
    // the helper is "svc #i; ret": continue at its return address
    m.w64(vm::STATE + vm::K_PC, m.r64(vm::STATE + 30 * 8));
    Ok(before)
}

// ---- encoding -------------------------------------------------------------------------------------------------------

fn encode(s: &Snapshot) -> Vec<u8> {
    let mut b = Vec::with_capacity(s.pages.len() * (mem::PAGE as usize + 8) + 4096);
    let put = |b: &mut Vec<u8>, v: u64| b.extend_from_slice(&v.to_le_bytes());
    b.extend_from_slice(MAGIC);
    put(&mut b, s.state.len() as u64);
    b.extend_from_slice(&s.state);
    put(&mut b, s.next);
    put(&mut b, s.regions.len() as u64);
    for (start, g) in &s.regions {
        for v in [*start, g.end, g.protection as u64, g.max_protection as u64, g.inheritance as u64, g.user_tag as u64,
                  g.share_mode as u64, g.external_pager as u64, g.offset] {
            put(&mut b, v);
        }
        b.extend_from_slice(&g.object.to_le_bytes());
    }
    put(&mut b, s.chunks.len() as u64);
    for c in &s.chunks {
        put(&mut b, c.start);
        put(&mut b, c.len);
        match &c.file {
            Some((f, offset)) => {
                put(&mut b, f.path.len() as u64);
                b.extend_from_slice(f.path.as_bytes());
                for v in [f.len, f.mtime as u64, f.mtime_nsec as u64, f.ino, *offset] { put(&mut b, v); }
            }
            None => put(&mut b, u64::MAX),
        }
    }
    put(&mut b, s.pages.len() as u64);
    for (at, data) in &s.pages {
        put(&mut b, *at);
        b.extend_from_slice(data);
    }
    b
}

fn decode(bytes: &[u8]) -> Option<Snapshot> {
    let mut at = 0usize;
    let mut take = |n: usize| -> Option<&[u8]> {
        let s = bytes.get(at..at.checked_add(n)?)?;
        at += n;
        Some(s)
    };
    if take(8)? != MAGIC { return None; }
    macro_rules! u64 { () => { u64::from_le_bytes(take(8)?.try_into().ok()?) } }
    if u64!() as usize != vm::STATE_SIZE { return None; }
    let state = take(vm::STATE_SIZE)?.to_vec();
    let next = u64!();
    let count = u64!() as usize;
    let mut regions = Vec::with_capacity(count.min(1 << 16));
    for _ in 0..count {
        let start = u64!();
        let mut region = Region::anonymous(0);
        region.end = u64!();
        region.protection = u64!() as u32;
        region.max_protection = u64!() as u32;
        region.inheritance = u64!() as u32;
        region.user_tag = u64!() as u32;
        region.share_mode = u64!() as u8;
        region.external_pager = u64!() != 0;
        region.offset = u64!();
        region.object = u128::from_le_bytes(take(16)?.try_into().ok()?);
        regions.push((start, region));
    }
    let count = u64!() as usize;
    let mut chunks = Vec::with_capacity(count.min(1 << 16));
    for _ in 0..count {
        let (start, len, path_len) = (u64!(), u64!(), u64!());
        let file = if path_len == u64::MAX { None } else {
            let path = String::from_utf8(take(path_len as usize)?.to_vec()).ok()?;
            let f = FileRef { path, len: u64!(), mtime: u64!() as i64, mtime_nsec: u64!() as i64, ino: u64!() };
            Some((f, u64!()))
        };
        chunks.push(Chunk { start, len, file });
    }
    let count = u64!() as usize;
    let mut pages = Vec::with_capacity(count.min(1 << 20));
    for _ in 0..count {
        let a = u64!();
        pages.push((a, take(mem::PAGE as usize)?.to_vec()));
    }
    Some(Snapshot { state, next, regions, chunks, pages })
}
