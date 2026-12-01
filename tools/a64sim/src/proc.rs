//! Guest processes. Each runs on its own host thread with its own wasmtime Store: its own 64 GB memory, its own
//! guest threads (thread.rs), file descriptors (sys.rs Fds) and Mach space; the Mach IPC state and the process table
//! are the kernel's (kernel.rs). A process starts the way x86Sim's libarm64jit starts one (linux/arm64jit/host.cpp
//! a64_host_main): map the executable and dyld_sim, hand dyld_sim the KernelArgs and the SyscallHelpers, call
//! _dyld_sim_prepare, then main.
//!
//! exit() unwinds the process's host thread with `Exit`; posix_spawn(POSIX_SPAWN_SETEXEC) with `Exec`, after which
//! the same task (pid, Mach space, file descriptors without FD_CLOEXEC) runs the new image.

use crate::kernel::{self, Proc, Task};
use crate::mem::{self, Arena, Mem};
use crate::sys::{self, fail, ret, x, Fds, Sys};
use crate::vm::{self, Host};
use crate::{macho, thread};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, OnceLock};
use wasmtime::*;

/// what every process of this run shares
pub struct Boot {
    pub root: String,
    pub trace: bool,
    pub engine: Engine,
}
pub static BOOT: OnceLock<Boot> = OnceLock::new();

/// A suspended child can be inspected before dyld runs; read only its Mach-O header and signature in that case.
pub(crate) fn code_signature(path: &str) -> std::io::Result<kernel::CodeSignature> {
    read_code_signature(&mut std::fs::File::open(path)?)
}

fn read_code_signature(r: &mut (impl Read + Seek)) -> std::io::Result<kernel::CodeSignature> {
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let mut header = [0; 32];
    r.seek(SeekFrom::Start(0))?;
    r.read_exact(&mut header)?;
    let mut slice = 0;
    if u32::from_be_bytes(header[..4].try_into().unwrap()) == 0xcafe_babe {
        let mut arch = [0; 20];
        for i in 0..u32::from_be_bytes(header[4..8].try_into().unwrap()) {
            r.seek(SeekFrom::Start(8 + 20 * i as u64))?;
            r.read_exact(&mut arch)?;
            if u32::from_be_bytes(arch[..4].try_into().unwrap()) == 0x0100_000c {
                slice = u32::from_be_bytes(arch[8..12].try_into().unwrap()) as u64;
                break;
            }
        }
        r.seek(SeekFrom::Start(slice))?;
        r.read_exact(&mut header)?;
    }
    if u32::from_le_bytes(header[..4].try_into().unwrap()) != 0xfeed_facf { return Err(invalid()); }
    let mut at = slice + 32;
    let mut sim_entitlements = None;
    for _ in 0..u32::from_le_bytes(header[16..20].try_into().unwrap()) {
        let mut cmd = [0; 8];
        r.seek(SeekFrom::Start(at))?;
        r.read_exact(&mut cmd)?;
        let size = u32::from_le_bytes(cmd[4..8].try_into().unwrap()) as u64;
        if size < 8 { return Err(invalid()); }
        if u32::from_le_bytes(cmd[..4].try_into().unwrap()) == 0x19 { // LC_SEGMENT_64
            if size < 72 { return Err(invalid()); }
            let mut segment = [0; 64];
            r.read_exact(&mut segment)?;
            if segment[..16].split(|&v| v == 0).next() == Some(b"__TEXT".as_slice()) {
                let count = u32::from_le_bytes(segment[56..60].try_into().unwrap()) as u64;
                if count > (size - 72) / 80 { return Err(invalid()); }
                for _ in 0..count {
                    let mut section = [0; 80];
                    r.read_exact(&mut section)?;
                    if section[..16].split(|&v| v == 0).next() == Some(b"__entitlements".as_slice()) {
                        let off = slice + u32::from_le_bytes(section[48..52].try_into().unwrap()) as u64;
                        let len = u64::from_le_bytes(section[40..48].try_into().unwrap());
                        sim_entitlements = Some((off, len));
                    }
                }
            }
        }
        if u32::from_le_bytes(cmd[..4].try_into().unwrap()) == 0x1d { // LC_CODE_SIGNATURE
            r.read_exact(&mut cmd)?;
            let off = slice + u32::from_le_bytes(cmd[..4].try_into().unwrap()) as u64;
            let len = u32::from_le_bytes(cmd[4..8].try_into().unwrap()) as u64;
            let file_len = r.seek(SeekFrom::End(0))?;
            if off.checked_add(len).is_none_or(|end| end > file_len) { return Err(invalid()); }
            let mut blob = vec![0; len as usize];
            r.seek(SeekFrom::Start(off))?;
            r.read_exact(&mut blob)?;
            let mut signature = parse_code_signature(&blob, sim_entitlements.is_some()).ok_or_else(invalid)?;
            if let Some((off, len)) = sim_entitlements {
                if off.checked_add(len).is_none_or(|end| end > file_len) { return Err(invalid()); }
                let mut xml = Vec::with_capacity(8 + len as usize);
                xml.extend_from_slice(&0xfade_7171u32.to_be_bytes());
                xml.extend_from_slice(&(8 + len as u32).to_be_bytes());
                xml.resize(8 + len as usize, 0);
                r.seek(SeekFrom::Start(off))?;
                r.read_exact(&mut xml[8..])?;
                signature.xml_entitlements = Some(xml);
            }
            return Ok(signature);
        }
        at += size;
    }
    Ok(kernel::CodeSignature::default())
}

fn parse_code_signature(blob: &[u8], has_sim_xml: bool) -> Option<kernel::CodeSignature> {
    let be = |b: &[u8], at: usize| b.get(at..at + 4).map(|v| u32::from_be_bytes(v.try_into().unwrap()));
    if be(blob, 0)? != 0xfade_0cc0 { return None; } // CS_SuperBlob
    let blob = blob.get(..be(blob, 4)? as usize)?;
    let mut cd = None;
    let mut platform = false;
    let (mut xml_entitlements, mut der_entitlements) = (None, None);
    for i in 0..be(blob, 8)? as usize {
        let slot = be(blob, 12 + i * 8)?;
        let off = be(blob, 16 + i * 8)? as usize;
        let data = blob.get(off..off.checked_add(be(blob, off + 4)? as usize)?)?;
        if slot == 0 && be(data, 0)? == 0xfade_0c02 { cd = Some(data); }
        if slot == 5 && !has_sim_xml && be(data, 0)? == 0xfade_7171 { xml_entitlements = Some(data.to_vec()); }
        if slot == 7 && be(data, 0)? == 0xfade_7172 { der_entitlements = Some(data.to_vec()); }
        if slot == 0x1_0000 && be(data, 0)? == 0xfade_0b01 {
            // The runtime's CMS signer is macOS Software Signing, chaining through Apple's code-signing CA.
            platform = [b"macOS Software Signing".as_slice(), b"Apple Code Signing Certification Authority", b"Apple Root CA"]
                .iter().all(|name| data.windows(name.len()).any(|w| w == *name));
        }
    }
    let cd = cd?;
    let string = |offset: usize| -> Option<Vec<u8>> {
        let b = cd.get(offset..)?;
        Some(b.get(..b.iter().position(|&v| v == 0)?)?.to_vec())
    };
    let identity = Some(string(be(cd, 20)? as usize)?);
    let team = if be(cd, 8)? >= 0x20200 && be(cd, 48)? != 0 { Some(string(be(cd, 48)? as usize)?) } else { None };
    // kern_exec.c excludes CS_ADHOC from proc csflags. arm64 enforces signatures; dyld_sim is platform-signed.
    let mut flags = 0x2200_0201 | (be(cd, 12)? & 0x0073_3b00);
    if platform { flags |= 0x0400_4000; } // CS_PLATFORM_BINARY | CS_ENTITLEMENTS_VALIDATED
    let cdhash = match *cd.get(37)? {
        2 | 3 => Some(Sha256::digest(cd)[..20].try_into().unwrap()),
        _ => None,
    };
    Some(kernel::CodeSignature { flags, identity, team, cdhash, xml_entitlements, der_entitlements })
}

/// a process to start
pub struct Start {
    pub task: Task,
    pub exe: String,
    pub argv: Vec<String>,
    pub env: Vec<String>,
    pub fds: Fds,
    /// its bootstrap port: a send right named `.1` in task `.0`'s space (None: a kernel port nobody serves)
    pub bootstrap: Option<(Task, u32)>,
}

/// ends the process: exit(status), or with a negative number the signal that killed it
#[derive(Debug)]
pub struct Exit(pub i32);
impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit({})", self.0)
    }
}
impl std::error::Error for Exit {}

/// replaces the process's image (posix_spawn with POSIX_SPAWN_SETEXEC)
#[derive(Debug)]
pub struct Exec(pub String, pub Vec<String>, pub Vec<String>);
impl std::fmt::Display for Exec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exec {}", self.0)
    }
}
impl std::error::Error for Exec {}

/// starts process `s` on a new host thread
pub fn spawn(s: Start) {
    let task = s.task;
    std::thread::Builder::new()
        .name(format!("pid {task}"))
        .stack_size(256 << 20)
        .spawn(move || {
            let status = process_main(s);
            kernel::proc_exit(task, status);
        })
        .expect("cannot start a process thread");
}

/// runs process `s` until it ends; returns its wait status
pub fn process_main(mut s: Start) -> i32 {
    // a wait status: exit(n) -> n << 8; killed by signal s -> s
    let wait_status = |code: i32| if code < 0 { -code } else { (code & 0xff) << 8 };
    loop {
        match run_image(&mut s) {
            Ok(code) => return wait_status(code),
            Err(e) => {
                if let Some(Exit(code)) = e.downcast_ref::<Exit>() {
                    return wait_status(*code);
                }
                if let Some(Exec(exe, argv, env)) = e.downcast_ref::<Exec>() {
                    (s.exe, s.argv, s.env) = (exe.clone(), argv.clone(), env.clone());
                    kernel::proc_exec(s.task, exe);
                    s.fds.close_on_exec();
                    s.bootstrap = None; // the task keeps its space, bootstrap port included
                    continue;
                }
                eprintln!("a64sim: pid {} ({}): {e:?}", s.task, s.exe);
                return 6; // SIGABRT
            }
        }
    }
}

/// runs one image of process `s` (from dyld_sim to exit); returns main's status
fn run_image(s: &mut Start) -> Result<i32> {
    let image_started = std::time::Instant::now();
    let boot = BOOT.get().expect("BOOT");
    let (root, engine) = (boot.root.as_str(), &boot.engine);
    // Comma-separated executable/job selectors also match a job's xpcproxy phase.
    let matches = |var: &str| std::env::var(var).is_ok_and(|names| names.split(',').filter(|n| !n.is_empty())
        .any(|n| s.exe.contains(n) || s.argv.iter().any(|a| a.contains(n))));
    let (trace, echo) = (boot.trace || matches("A64SIM_TRACE"), matches("A64SIM_STDERR"));
    let exe = s.exe.clone();
    // ---- the 64 GB memory64 and the table every batch module shares
    let pages = mem::WINDOW_HI / 0x10000;
    let sys = Sys {
        mem: Mem { base: std::ptr::null_mut() }, arena: Arena::new(), thunks: Vec::new(), missing_logged: HashSet::new(),
        self_: 0, tsd: 0, errno: 0, stub_files: HashMap::new(), stub_fds: HashMap::new(),
        fds: std::mem::take(&mut s.fds), image_infos: 0, stack_top: 0, stack_size: 8 << 20, trace, echo,
        next_port: crate::dsnap::FIRST_PORT, dyld_snapshot: None,
        th: Default::default(), kq: Default::default(), task: s.task, bell: kernel::bell(s.task), spawn: Default::default(),
        io: Default::default(),
    };
    // the kernel's ports the task starts with: send rights at fixed names (task, its main thread, host, the special
    // ports task_get_special_port gives); the bootstrap port is the one it was given
    {
        let mut mm = kernel::mach(s.task);
        if let Some((from, name)) = s.bootstrap {
            mm.inherit_send(from, name, sys::BOOTSTRAP_PORT as u32);
        }
        for n in [sys::TASK_PORT, sys::THREAD_PORT, sys::HOST_PORT, sys::BOOTSTRAP_PORT] {
            mm.kernel_name(n as u32);
        }
        for w in 0..=16u32 {
            mm.kernel_name(0x70_0003 + 0x100 * w);
        }
    }
    let mut store = Store::new(engine, Host::new(Mem { base: std::ptr::null_mut() }, None, sys, trace));
    // every translated batch is a module instance: wasmtime's default limit (10000 per store) stopped backboardd
    store.limiter(|h| h as &mut dyn wasmtime::ResourceLimiter);
    let memory = Memory::new(&mut store, MemoryType::new64(pages, Some(pages))?)
        .map_err(|e| format_err!("cannot create a {} GB memory64: {e:?}", mem::WINDOW_HI >> 30))?;
    let table = Table::new(&mut store, TableType::new(RefType::FUNCREF, 1, None)?, Ref::Func(None))?;
    let mem = Mem { base: memory.data_ptr(&store) };
    let mut linker: Linker<Host> = Linker::new(engine);
    linker.define(&store, "env", "memory", memory)?;
    linker.define(&store, "env", "table", table)?;
    vm::link_imports(&mut linker)?;
    vm::link_runtime(&mut store, &mut linker)?;
    {
        let h = store.data_mut();
        h.mem = mem;
        h.sys.mem = mem;
        h.table = Some(table);
        h.linker = Some(Arc::new(linker));
    }

    // ---- the thread: pthread_t, TSD (tpidrro_el0), errno, stack
    let caps = crate::commpage(mem);
    let h = store.data_mut();
    h.sys.arena.regions.map(0, mem::WINDOW_LO, mem::Region {
        protection: 0, max_protection: 0, share_mode: 3, ..mem::Region::anonymous(0)
    });
    h.sys.arena.regions.map(0xF_FFFF_C000, mem::PAGE, mem::Region {
        protection: 1, max_protection: 1, ..mem::Region::anonymous(0)
    });
    let self_ = h.sys.arena.alloc(mem, 0x4000);
    let tsd = self_ + 0x1000;
    let errno = self_ + 0x800;
    mem.w64(tsd, self_); // slot 0: pthread_self
    mem.w64(tsd + 8, errno); // slot 1: errno pointer
    mem.w64(tsd + 24, sys::THREAD_PORT); // slot 3: mach thread self
    let stack_size = h.sys.stack_size;
    let guard = h.sys.arena.reserve(stack_size + mem::PAGE, mem::PAGE - 1);
    mem.zero_map(guard, stack_size + mem::PAGE);
    h.sys.arena.regions.map(guard, mem::PAGE, mem::Region { protection: 0, share_mode: 3, ..mem::Region::anonymous(30) });
    let stack = guard + mem::PAGE;
    h.sys.arena.regions.map(stack, stack_size, mem::Region::anonymous(30));
    let stack_top = (stack + stack_size - 0x100) & !15;
    h.sys.self_ = self_;
    h.sys.tsd = tsd;
    h.sys.errno = errno;
    h.sys.stack_top = stack_top;
    h.stack_top = stack_top;
    mem.w64(vm::STATE + vm::K_TPIDRRO, tsd);
    mem.w64(vm::STATE + vm::K_MONITOR, u64::MAX);
    mem.w32(vm::STATE + vm::K_BUDGET, thread::SLICE);
    h.sys.th.add_main(self_, tsd, errno, stack_top, stack_size);

    // ---- stub dylibs for the three host libraries, from the cache placeholders' export tries
    let cache_dir = format!("{root}/System/Library/Caches/com.apple.dyld");
    let cache = macho::Cache::open(&format!("{cache_dir}/dyld_sim_shared_cache_arm64")).map_err(|e| format_err!("{e}"))?;
    kernel::procs(|ps| ps.get_mut(&s.task).map(|p| p.platform = cache.platform()));
    // one copy per content in the temp dir, shared by every run (the files are the same until the runtime changes):
    // dyld_sim opens them by path and records that path (F_GETPATH)
    let stub_dir = std::env::temp_dir().join("a64sim-stubs");
    std::fs::create_dir_all(&stub_dir)?;
    let mut nfunc = 0;
    for lib in ["kernel", "platform", "pthread"] {
        let install = format!("/usr/lib/system/libsystem_{lib}.dylib");
        let at = cache.image(&install).ok_or_else(|| format_err!("{install} is not in the cache"))?;
        let exports = cache.exports(at).map_err(|e| format_err!("{install}: {e}"))?;
        let (mut funcs, mut data) = (Vec::new(), Vec::new());
        for name in exports.keys() {
            if let Some(bytes) = sys::data_export(name, caps) {
                data.push((name.clone(), bytes));
            } else {
                let i = h.sys.add_thunk(name, sys::handler(name));
                funcs.push((name.clone(), i));
            }
        }
        nfunc += funcs.len();
        let bytes = macho::stub_dylib(&install, &funcs, &data, cache.platform());
        let hash = {
            use std::hash::{Hash, Hasher};
            let mut st = std::collections::hash_map::DefaultHasher::new();
            bytes.hash(&mut st);
            st.finish()
        };
        let path = stub_dir.join(format!("libsystem_{lib}-{hash:016x}.dylib"));
        if !path.exists() {  // written once, atomically (another run or process may be writing the same file)
            let tmp = stub_dir.join(format!(".{lib}.{}.{}.tmp", std::process::id(), s.task));
            std::fs::write(&tmp, &bytes)?;
            std::fs::rename(&tmp, &path)?;
        }
        h.sys.stub_files.insert(install, path.display().to_string());
    }
    if trace {
        eprintln!("a64sim: pid {}: stub dylibs: {nfunc} functions in {}", s.task, stub_dir.display());
    }

    // ---- dyld_sim's SyscallHelpers: version 18, then one "svc #i; ret" stub per helper
    let n = sys::DYLD_HELPERS.len() as u64;
    let code = h.sys.arena.alloc(mem, 8 * n);
    let vt = h.sys.arena.alloc(mem, 8 * (n + 1));
    mem.w64(vt, 18);
    for (k, (name, f)) in sys::DYLD_HELPERS.iter().enumerate() {
        let i = h.sys.add_thunk(&format!("dyld_sim helper {name}"), *f);
        mem.w32(code + 8 * k as u64, 0xd400_0001 | (i << 5));
        mem.w32(code + 8 * k as u64 + 4, 0xd65f_03c0);
        mem.w64(vt + 8 * (k as u64 + 1), code + 8 * k as u64);
    }
    h.sys.image_infos = h.sys.arena.alloc(mem, 0x1000);
    mem.w32(h.sys.image_infos, 17);

    // ---- the executable (at its link address) and dyld_sim (anywhere)
    let exe_file = std::fs::read(&exe)?;
    let main_img = macho::parse(&exe_file).map_err(|e| format_err!("{exe}: {e}"))?;
    let signature = kernel::procs(|ps| ps.get(&s.task).unwrap().signature.clone());
    if signature.get().is_none() {
        let parsed = read_code_signature(&mut std::io::Cursor::new(&exe_file))?;
        let _ = signature.set(parsed);
    }
    if main_img.lo() < mem::WINDOW_LO {
        bail!("{exe}: segments below {:#x} (not a 64-bit PIE executable with __PAGEZERO)", mem::WINDOW_LO);
    }
    let main_mh = crate::map_image(mem, &mut h.sys.arena, &exe, &main_img, 0);
    let dyld_path = format!("{root}/usr/lib/dyld_sim");
    let dyld_img = macho::parse(&std::fs::read(&dyld_path)?).map_err(|e| format_err!("{dyld_path}: {e}"))?;
    let dyld_base = h.sys.arena.reserve(dyld_img.hi() - dyld_img.lo(), mem::PAGE - 1);
    let slide = dyld_base.wrapping_sub(dyld_img.lo());
    let dyld_mh = crate::map_image(mem, &mut h.sys.arena, &dyld_path, &dyld_img, slide);
    let dyld_entry = dyld_img.unixthread_pc.ok_or_else(|| format_err!("dyld_sim has no LC_UNIXTHREAD"))?.wrapping_add(slide);
    if std::env::var_os("A64SIM_PROFILE").is_some() {
        eprintln!("a64sim: profile_image task={} path={} mh={dyld_mh:#x} entry={dyld_entry:#x}", s.task, dyld_path);
    }
    let _sampler = GuestSampler::start(mem, s.task);

    // ---- KernelArgs as dyld_sim expects them: mainExecutable, argc, argv..., 0, envp..., 0, apple..., 0
    let argv = &s.argv;
    // dyld_sim needs the runtime root and its cache whatever the parent passed
    let mut env = s.env.clone();
    for (k, v) in [("DYLD_ROOT_PATH", root.to_string()), ("DYLD_SHARED_CACHE_DIR", format!("{cache_dir}/"))] {
        if !env.iter().any(|e| e.starts_with(&format!("{k}="))) {
            env.push(format!("{k}={v}"));
        }
    }
    // executable_boothash: XNU's per-boot hash (32 hex digits); libmalloc requires it of the processes it gives a
    // hardened identity (launchd_sim: "BUG IN LIBMALLOC: couldn't find executable_boothash")
    let apple = vec![format!("executable_path={exe}"), "stack_guard=0x5a5a5a5a5a5a5a00".to_string(),
                     "malloc_entropy=0x1234567,0x89abcdef".to_string(), "ptr_munge=0x0".to_string(),
                     "executable_boothash=5a17ba5e0b00749a5c1d0e0f1a2b3c4d".to_string()];
    let mut words: Vec<u64> = vec![main_mh, argv.len() as u64];
    for st in argv {
        words.push(mem.put_cstr(&mut h.sys.arena, st));
    }
    words.push(0);
    let env_at = words.len();
    for st in &env {
        words.push(mem.put_cstr(&mut h.sys.arena, st));
    }
    words.push(0);
    let apple_at = words.len();
    for st in &apple {
        words.push(mem.put_cstr(&mut h.sys.arena, st));
    }
    words.push(0);
    let ka = h.sys.arena.alloc(mem, 8 * words.len() as u64);
    for (i, w) in words.iter().enumerate() {
        mem.w64(ka + 8 * i as u64, *w);
    }
    let (gargv, genvp, gapple) = (ka + 16, ka + 8 * env_at as u64, ka + 8 * apple_at as u64);
    let glue = h.sys.arena.alloc(mem, 16);
    let argc = argv.len() as u64;

    // ---- a process spawned suspended waits here until it is resumed
    let bell = h.sys.bell.clone();
    while kernel::procs(|ps| ps.get(&s.task).map_or(false, |p| p.suspended)) {
        if let Some(sig) = pending_signal(h) { return Err(Exit(-sig).into()); }
        bell.wait(None);
    }

    // ---- a dyld launch snapshot of the same inputs replaces _dyld_sim_prepare's mapping and binding (dsnap.rs).
    // Variables that change at every boot or launch but that dyld does not read count only by their size (each
    // string has pages of its own, so the layout is the same); the restored process gets this launch's strings.
    let keyed_env: Vec<String> = env.iter().map(|e| {
        let name = e.split('=').next().unwrap_or("");
        if crate::dsnap::VOLATILE_ENV.contains(&name) {
            format!("{name}= {} pages", (e.len() as u64 + 1).div_ceil(mem::PAGE))
        } else {
            e.clone()
        }
    }).collect();
    let mut inputs: Vec<&str> = vec![root, &dyld_path];
    inputs.extend(argv.iter().chain(&keyed_env).chain(&apple).map(String::as_str));
    let mut stubs: Vec<&str> = h.sys.stub_files.values().map(String::as_str).collect();
    stubs.sort();
    inputs.extend(stubs);
    let snapshot_path = crate::dsnap::path(&exe, &inputs);
    let snapshot = snapshot_path.as_deref().and_then(crate::dsnap::load);
    if snapshot.is_none() { h.sys.dyld_snapshot = snapshot_path; }
    let strings: Vec<(u64, &str)> = argv.iter().zip(&words[2..]).chain(env.iter().zip(&words[env_at..]))
        .chain(apple.iter().zip(&words[apple_at..])).map(|(st, &at)| (at, st.as_str())).collect();

    // ---- _dyld_sim_prepare(argc, argv, envp, apple, mainExecutableMH, dyldMH, dyldSlide, helpers, &glue) -> main
    let result = (|| -> Result<i32> {
        let main_fn = match &snapshot {
            Some(snapshot) => {
                let before = crate::dsnap::apply(&mut store, snapshot)?;
                for &(at, st) in &strings {
                    mem.bytes(at, mem::page_up(st.len() as u64 + 1) as usize).fill(0);
                    mem.write(at, st.as_bytes());
                }
                if trace { eprintln!("a64sim: pid {}: dyld snapshot restored", s.task); }
                vm::resume_guest(&mut store, &before)?
            }
            None => vm::call_guest(&mut store, dyld_entry, &[argc, gargv, genvp, gapple, main_mh, dyld_mh, slide, vt, glue])?,
        };
        if trace {
            eprintln!("a64sim: pid {}: dyld_sim prepared; main at {main_fn:#x}", s.task);
        }
        if std::env::var_os("A64SIM_PROCS").is_some() {
            let spawned = kernel::procs(|ps| ps.get(&s.task).and_then(|p| p.spawned_at)).map(|t| t.elapsed());
            eprintln!("a64sim: pid {}: image ready {}: image {:.1} ms, since spawn {:.1} ms",
                      s.task, exe, image_started.elapsed().as_secs_f64() * 1000.0,
                      spawned.unwrap_or_default().as_secs_f64() * 1000.0);
        }
        if main_fn == 0 {
            bail!("_dyld_sim_prepare returned no main");
        }
        let status = vm::call_guest(&mut store, main_fn, &[argc, gargv, genvp, gapple])? as i32;
        // exit(status) of libsystem_c: atexit handlers and stdio flush, then __exit (sys.rs h_exit)
        let libc_at = cache.image("/usr/lib/system/libsystem_c.dylib").ok_or_else(|| format_err!("no libsystem_c in the cache"))?;
        if let Some(exit) = cache.exports(libc_at).ok().and_then(|e| e.get("_exit").copied().flatten()) {
            vm::call_guest(&mut store, exit, &[status as u64])?;
        }
        Ok(status)
    })();
    // SETEXEC unwinds the Store too: transfer its descriptors before dropping the old guest image.
    s.fds = std::mem::take(&mut store.data_mut().sys.fds);
    crate::report_stats(store.data());
    result
}

// ---- posix_spawn ---------------------------------------------------------------------------------------------------

const POSIX_SPAWN_SETEXEC: u16 = 0x40;
const POSIX_SPAWN_START_SUSPENDED: u16 = 0x80;
const POSIX_SPAWN_CLOEXEC_DEFAULT: u16 = 0x4000;

/// posix_spawnattr_t and posix_spawn_file_actions_t: the guest's opaque pointer holds an id of ours
#[derive(Default)]
pub struct SpawnState {
    next: u64,
    attrs: HashMap<u64, Attr>,
    actions: HashMap<u64, Vec<Action>>,
}
#[derive(Default, Clone)]
struct Attr {
    flags: u16,
    /// special ports (which, name in the parent)
    special: Vec<(u32, u32)>,
}
#[derive(Clone)]
enum Action {
    Open(i32, String, i32, u32),
    Dup2(i32, i32),
    Close(i32),
    Inherit(i32),
}

/// A64SIM_GUEST_SAMPLE=<ms>: a diagnostic thread reads the running guest thread's lr and frame-pointer chain every
/// <ms> ms (registers are stored to the CpuState as they are written) and, when the process ends, writes
/// "count lr caller1 caller2 ..." lines to /tmp/a64sim-gsample-<task>.txt. Host samplers see translated code only as
/// separate batches; this recovers the guest's callers. Reads go through mach_vm_read_overwrite, so a stale or
/// garbage frame pointer ends the walk instead of faulting the host.
struct GuestSampler {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl GuestSampler {
    fn start(mem: Mem, task: u32) -> Option<GuestSampler> {
        let base = mem.base as u64;
        let ms: u64 = std::env::var("A64SIM_GUEST_SAMPLE").ok()?.parse().ok().filter(|&ms| ms > 0)?;
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new().name(format!("guest sampler {task}")).spawn(move || {
            unsafe extern "C" {
                static mach_task_self_: u32;
                fn mach_vm_read_overwrite(task: u32, address: u64, size: u64, data: u64, out: *mut u64) -> i32;
            }
            let read = |guest: u64| -> Option<[u64; 2]> {
                if !(mem::WINDOW_LO..mem::WINDOW_HI - 16).contains(&guest) || guest & 7 != 0 { return None; }
                let mut pair = [0u64; 2];
                let mut got = 0u64;
                let r = unsafe { mach_vm_read_overwrite(mach_task_self_, base + guest, 16,
                                                        pair.as_mut_ptr() as u64, &mut got) };
                (r == 0 && got == 16).then_some(pair)
            };
            let dump = |stacks: &HashMap<Vec<u64>, u64>| {
                let mut rows: Vec<_> = stacks.iter().collect();
                rows.sort_by(|a, b| b.1.cmp(a.1));
                let text: String = rows.iter().map(|(stack, n)| {
                    let frames: Vec<String> = stack.iter().map(|a| format!("{a:#x}")).collect();
                    format!("{n} {}\n", frames.join(" "))
                }).collect();
                let _ = std::fs::write(format!("/tmp/a64sim-gsample-{task}.txt"), text);
            };
            let mut stacks: HashMap<Vec<u64>, u64> = HashMap::new();
            let mut ticks = 0u64;
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(ms));
                // the CpuState sits below the window (always mapped); frames must be inside it
                let (fp, lr) = unsafe { (((base + vm::STATE + 29 * 8) as *const u64).read_volatile(),
                                         ((base + vm::STATE + 30 * 8) as *const u64).read_volatile()) };
                let mut stack = vec![lr];
                let mut fp = fp;
                while stack.len() < 64 {
                    let Some([next, ret]) = read(fp) else { break };
                    if ret == 0 { break; }
                    stack.push(ret);
                    if next <= fp { break; }
                    fp = next;
                }
                *stacks.entry(stack).or_default() += 1;
                ticks += 1;
                // a64sim is usually stopped by a signal, which skips Drop: keep the file current
                if ticks % (5000 / ms).max(1) == 0 { dump(&stacks); }
            }
            dump(&stacks);
        }).ok()?;
        Some(GuestSampler { stop, thread: Some(thread) })
    }
}
impl Drop for GuestSampler {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

fn cstrs(m: Mem, mut a: u64) -> Vec<String> {
    let mut v = Vec::new();
    if a == 0 {
        return v;
    }
    loop {
        let p = m.r64(a);
        if p == 0 {
            return v;
        }
        v.push(m.cstr(p));
        a += 8;
    }
}

/// posix_spawnattr_init(attr) / posix_spawn_file_actions_init(fa)
fn h_init(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let fa = c.data().sys.thunks[i as usize].name.contains("file_actions");
    let at = x(c, 0);
    let st = &mut c.data_mut().sys.spawn;
    st.next += 1;
    let id = st.next;
    if fa {
        st.actions.insert(id, Vec::new());
    } else {
        st.attrs.insert(id, Attr::default());
    }
    c.data().mem.w64(at, id);
    ret(c, 0);
    Ok(())
}
fn h_destroy(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let fa = c.data().sys.thunks[i as usize].name.contains("file_actions");
    let id = c.data().mem.r64(x(c, 0));
    let st = &mut c.data_mut().sys.spawn;
    if fa { st.actions.remove(&id); } else { st.attrs.remove(&id); }
    ret(c, 0);
    Ok(())
}
fn attr<'a>(c: &'a mut Caller<'_, Host>, a: u64) -> Option<&'a mut Attr> {
    let id = if a == 0 { 0 } else { c.data().mem.r64(a) };
    c.data_mut().sys.spawn.attrs.get_mut(&id)
}
/// posix_spawnattr_setflags(attr, flags) / getflags(attr, *flags)
fn h_flags(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let get = c.data().sys.thunks[i as usize].name.contains("get");
    let (a, v) = (x(c, 0), x(c, 1));
    let m = c.data().mem;
    match attr(c, a) {
        Some(at) if get => {
            let f = at.flags;
            m.write(v, &f.to_le_bytes());
            ret(c, 0);
        }
        Some(at) => {
            at.flags = v as u16;
            ret(c, 0);
        }
        None => ret(c, libc::EINVAL as u64),
    }
    Ok(())
}
/// posix_spawnattr_setspecialport_np(attr, port, which)
fn h_specialport(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (a, port, which) = (x(c, 0), x(c, 1) as u32, x(c, 2) as u32);
    match attr(c, a) {
        Some(at) => {
            at.special.retain(|(w, _)| *w != which);
            at.special.push((which, port));
            ret(c, 0);
        }
        None => ret(c, libc::EINVAL as u64),
    }
    Ok(())
}
/// posix_spawn_file_actions_addopen(fa, fd, path, oflag, mode) / adddup2(fa, fd, newfd) / addclose(fa, fd) /
/// addinherit_np(fa, fd)
fn h_action(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let m = c.data().mem;
    let id = m.r64(x(c, 0));
    let fd = x(c, 1) as i32;
    let act = if name.contains("addopen") {
        Action::Open(fd, m.cstr(x(c, 2)), x(c, 3) as i32, x(c, 4) as u32)
    } else if name.contains("adddup2") {
        Action::Dup2(fd, x(c, 2) as i32)
    } else if name.contains("addclose") {
        Action::Close(fd)
    } else {
        Action::Inherit(fd)
    };
    match c.data_mut().sys.spawn.actions.get_mut(&id) {
        Some(v) => {
            v.push(act);
            ret(c, 0);
        }
        None => ret(c, libc::EINVAL as u64),
    }
    Ok(())
}

/// posix_spawn(*pid, path, file_actions, attr, argv, envp) / posix_spawnp (path searched in PATH)
fn h_posix_spawn(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let search = c.data().sys.thunks[i as usize].name.ends_with("spawnp");
    let m = c.data().mem;
    let (pidp, path, fa, at, argv, envp) = (x(c, 0), m.cstr(x(c, 1)), x(c, 2), x(c, 3), x(c, 4), x(c, 5));
    let argv = cstrs(m, argv);
    let env = cstrs(m, envp);
    let mut exe = path.clone();
    if search && !path.contains('/') {
        let p = env.iter().find_map(|e| e.strip_prefix("PATH=")).unwrap_or("/usr/bin:/bin").to_string();
        if let Some(d) = p.split(':').find(|d| std::path::Path::new(&format!("{d}/{path}")).exists()) {
            exe = format!("{d}/{path}");
        }
    }
    if !std::path::Path::new(&exe).is_file() {
        ret(c, libc::ENOENT as u64);
        return Ok(());
    }
    let attrs = attr(c, at).cloned().unwrap_or_default();
    let actions = if fa == 0 { Vec::new() } else {
        let id = m.r64(fa);
        c.data().sys.spawn.actions.get(&id).cloned().unwrap_or_default()
    };
    let parent = c.data().sys.task;
    if c.data().trace || std::env::var_os("A64SIM_PROCS").is_some() {
        eprintln!("a64sim: pid {parent}: posix_spawn {exe} {argv:?} flags {:#x}", attrs.flags);
    }
    // the child's file descriptors: the parent's (or none with POSIX_SPAWN_CLOEXEC_DEFAULT), then the actions
    let mut fds = if attrs.flags & POSIX_SPAWN_CLOEXEC_DEFAULT != 0 {
        let keep: Vec<i32> = actions.iter().filter_map(|a| if let Action::Inherit(f) = a { Some(*f) } else { None }).collect();
        c.data().sys.fds.fork_only(&keep)
    } else {
        c.data().sys.fds.fork()
    };
    for a in &actions {
        match a {
            // stdio stays a64sim's (as dup2 onto 0-2 does in sys.rs): the jobs' output shows
            Action::Open(fd, _, _, _) | Action::Dup2(_, fd) | Action::Close(fd) if (0..=2).contains(fd) => {}
            Action::Open(fd, p, fl, mode) => {
                let cs = std::ffi::CString::new(p.as_str()).unwrap();
                let h = unsafe { libc::open(cs.as_ptr(), *fl, *mode as libc::c_uint) };
                if h >= 0 {
                    fds.set(*fd, h);
                }
            }
            Action::Dup2(from, to) => {
                let h = unsafe { libc::dup(fds.host(*from)) };
                if h >= 0 {
                    fds.set(*to, h);
                }
            }
            Action::Close(fd) => {
                fds.close(*fd);
            }
            Action::Inherit(_) => {}
        }
    }
    // its bootstrap port: the attribute's, else the parent's
    let boot_name = attrs.special.iter().find(|(w, _)| *w == 4).map(|(_, n)| *n).unwrap_or(sys::BOOTSTRAP_PORT as u32);
    if attrs.flags & POSIX_SPAWN_SETEXEC != 0 {
        if boot_name != sys::BOOTSTRAP_PORT as u32 {
            // the new image's bootstrap port: move the right to the fixed name
            let mut mm = kernel::mach(parent);
            mm.inherit_send(parent, boot_name, sys::BOOTSTRAP_PORT as u32);
        }
        c.data_mut().sys.fds = fds;
        return Err(Exec(exe, argv, env).into());
    }
    let task = kernel::new_pid();
    kernel::proc_add(task, Proc { parent, path: exe.clone(), suspended: attrs.flags & POSIX_SPAWN_START_SUSPENDED != 0, ..Proc::default() }, true);
    kernel::mach(parent).inherit_registered(parent, task);
    if pidp != 0 {
        m.w32(pidp, task);
    }
    spawn(Start { task, exe, argv, env, fds, bootstrap: Some((parent, boot_name)) });
    ret(c, 0);
    Ok(())
}

// ---- other processes -------------------------------------------------------------------------------------------

/// wait4(pid, *status, options, *rusage) / waitpid(pid, *status, options): a child that ended (pid -1: any)
fn h_wait4(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (pid, st, opts) = (x(c, 0) as i32, x(c, 1), x(c, 2) as i32);
    let me = c.data().sys.task;
    let found = kernel::procs(|ps| {
        let mut any_child = false;
        for (&t, p) in ps.iter_mut() {
            if p.parent != me || p.reaped || (pid > 0 && t != pid as u32) {
                continue;
            }
            any_child = true;
            if let Some(s) = p.status {
                p.reaped = true;
                return Ok(Some((t, s)));
            }
        }
        if any_child { Ok(None) } else { Err(()) }
    });
    match found {
        Ok(Some((t, s))) => {
            if st != 0 {
                c.data().mem.w32(st, s as u32);
            }
            ret(c, t as u64);
        }
        Ok(None) if opts & libc::WNOHANG != 0 => ret(c, 0),
        Ok(None) => thread::block_described(c, thread::Wait::Mach, None, |_| {
            use std::fmt::Write as _;
            let mut text = format!("waitpid requested_pid={pid} options={opts:#x} children=[");
            kernel::procs(|ps| {
                for (&child, process) in ps {
                    if process.parent == me && !process.reaped && (pid <= 0 || child == pid as u32) {
                        let _ = write!(text, "pid={child} path={} status={:?}; ", process.path, process.status);
                    }
                }
            });
            text.push(']');
            Some(text)
        }),
        Err(()) => fail(c, libc::ECHILD),
    }
    Ok(())
}

/// kill(pid, sig): to this process, SIGABRT and friends end it; to another, the signal is noted and it ends at its
/// next scheduling (no guest signal handlers); SIGCONT resumes one spawned suspended; 0 checks it exists
fn h_kill(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (pid, sig) = (x(c, 0) as i32, x(c, 1) as i32);
    let me = c.data().sys.task;
    let t = if pid == 0 || pid as u32 == me { me } else { pid as u32 };
    let alive = kernel::procs(|ps| ps.get(&t).map_or(false, |p| p.status.is_none()));
    if !alive {
        fail(c, libc::ESRCH);
        return Ok(());
    }
    match sig {
        0 => {}
        libc::SIGCONT => {
            kernel::procs(|ps| ps.get_mut(&t).map(|p| p.suspended = false));
            kernel::bell(t).ring();
        }
        libc::SIGCHLD | libc::SIGURG | libc::SIGWINCH | libc::SIGINFO => {}
        _ if t == me => {
            eprintln!("a64sim: pid {me}: signal {sig} to itself (lr {:#x})", x(c, 30));
            return Err(Exit(-sig).into());
        }
        _ => {
            kernel::procs(|ps| ps.get_mut(&t).map(|p| p.signal = Some(sig)));
            kernel::bell(t).ring();
        }
    }
    ret(c, 0);
    Ok(())
}

/// pid_resume(pid) / task_resume(task): a process spawned suspended starts
fn h_resume(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let pid = x(c, 0) as u32;
    kernel::procs(|ps| ps.get_mut(&pid).map(|p| p.suspended = false));
    kernel::bell(pid).ring();
    ret(c, 0);
    Ok(())
}

/// A new session is guest kernel state; calling host setsid would change the runner's session instead.
fn h_setsid(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let task = c.data().sys.task;
    let result = kernel::procs(|ps| {
        if ps.values().any(|p| p.pgrp == task && p.status.is_none()) {
            return false;
        }
        let Some(p) = ps.get_mut(&task) else { return false };
        p.session = task;
        p.pgrp = task;
        true
    });
    if result { ret(c, task as u64); } else { fail(c, libc::EPERM); }
    Ok(())
}

fn h_getppid(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let me = c.data().sys.task;
    let p = kernel::procs(|ps| ps.get(&me).map_or(1, |p| p.parent));
    ret(c, p as u64);
    Ok(())
}

/// libproc's proc_pidpath / proc_pidpath_audittoken return zero bytes on failure, with errno preserved.
fn h_pidpath(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let (arg, buf, size) = (x(c, 0), x(c, 1), x(c, 2));
    let audited = c.data().sys.thunks[i as usize].name.contains("audittoken");
    let m = c.data().mem;
    let result = if size < 1024 {
        Err(libc::ENOMEM)
    } else if size > 4096 {
        Err(libc::EOVERFLOW)
    } else if audited && arg == 0 {
        Err(libc::EFAULT)
    } else {
        let pid = if audited { m.r32(arg + 20) } else { arg as u32 };
        kernel::procs(|ps| {
            let p = ps.get(&pid).filter(|p| p.status.is_none()).ok_or(libc::ESRCH)?;
            if audited && m.r32(arg + 28) != 1 { return Err(libc::ESRCH); }
            if buf == 0 { return Err(libc::EFAULT); }
            if p.path.len() >= size as usize { return Err(libc::ENOMEM); }
            m.write(buf, p.path.as_bytes());
            m.write(buf + p.path.len() as u64, &[0]);
            Ok(p.path.len() as u64)
        })
    };
    match result {
        Ok(len) => ret(c, len),
        Err(error) => { fail(c, error); ret(c, 0); }
    }
    Ok(())
}

/// a signal another process sent: ends this one (checked by the scheduler)
pub fn pending_signal(h: &Host) -> Option<i32> {
    kernel::procs(|ps| ps.get_mut(&h.sys.task).and_then(|p| p.signal.take()))
}

pub fn handler(b: &str) -> Option<sys::Handler> {
    Some(match b {
        "posix_spawn" | "posix_spawnp" => h_posix_spawn,
        "posix_spawnattr_init" | "posix_spawn_file_actions_init" => h_init,
        "posix_spawnattr_destroy" | "posix_spawn_file_actions_destroy" => h_destroy,
        "posix_spawnattr_setflags" | "posix_spawnattr_getflags" => h_flags,
        "posix_spawnattr_setspecialport_np" => h_specialport,
        "posix_spawn_file_actions_addopen" | "posix_spawn_file_actions_adddup2" | "posix_spawn_file_actions_addclose"
        | "posix_spawn_file_actions_addinherit_np" => h_action,
        "wait4" | "waitpid" => h_wait4,
        "kill" => h_kill,
        "setsid" => h_setsid,
        "pid_resume" | "task_resume" => h_resume,
        "getppid" => h_getppid,
        "proc_pidpath" | "proc_pidpath_audittoken" => h_pidpath,
        // the other attributes (signal masks, QoS, personas, CPU monitors, ...) are accepted
        s if s.starts_with("posix_spawnattr_") || s.starts_with("posix_spawn_file_actions_") => {
            fn zero(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
                ret(c, 0);
                Ok(())
            }
            zero
        }
        _ => return None,
    })
}

/// A process's store: one 64 GiB memory and one function table (grown up to their declared maximum, as without a
/// limiter), and as many module instances as translated batches (wasmtime's default stops at 10000).
impl ResourceLimiter for Host {
    fn memory_growing(&mut self, _current: usize, desired: usize, maximum: Option<usize>) -> Result<bool> {
        Ok(maximum.is_none_or(|m| desired <= m))
    }
    fn table_growing(&mut self, _current: usize, desired: usize, maximum: Option<usize>) -> Result<bool> {
        Ok(maximum.is_none_or(|m| desired <= m))
    }
    fn instances(&self) -> usize {
        usize::MAX
    }
}
