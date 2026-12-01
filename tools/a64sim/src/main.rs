//! a64sim: runs arm64 iOS-simulator executables through WebAssembly: Apple's own dyld_sim and dyld shared cache
//! (libSystem, libc, malloc, ...) translated while they run (tools/a64wasm, dynamic mode) into wasm modules that share
//! one 64 GB memory64 per process, executed by wasmtime. The three libraries a simulator takes from its host
//! (libsystem_kernel, libsystem_platform, libsystem_pthread) are implemented here (sys.rs, thread.rs, kq.rs, mach.rs,
//! proc.rs); the processes a program spawns run alongside it (proc.rs, kernel.rs).
//!
//!   a64sim --root <iOS RuntimeRoot> [--device <dir>] [--simhost] [--trace] <executable> [args...]
//!   --simhost: the program's bootstrap port is CoreSimulator's (launchd_sim's handshake, mach.rs Service::SimHost)
//!   A64SIM_STATS=1: translation statistics at exit; A64SIM_PROCS=1: every posix_spawn
//!   $A64SIM_CACHE_DIR (default ~/.cache/a64sim): translations and mmap-ready compiled batch modules (xcache.rs),
//!   dyld launch snapshots (dsnap.rs); A64SIM_CACHE=0 disables all caches; A64SIM_MODULE_CACHE=0 disables
//!   compiled-module disk storage; A64SIM_DYLD_SNAPSHOT=0 disables dyld snapshots (A64SIM_DYLD_SNAPSHOT_MB: their cap)

mod dsnap;
mod kernel;
mod kq;
mod cg;
mod io;
mod iokit;
mod mach;
mod macho;
mod mem;
mod proc;
mod sys;
mod thread;
mod vm;
mod xcache;

use mem::Mem;
use std::sync::LazyLock;
use vm::Host;
use wasmtime::*;

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("a64sim: {msg}");
    std::process::exit(1);
}

/// $A64SIM_CACHE_DIR (default ~/.cache/a64sim): translations/ includes serialized batch modules; A64SIM_CACHE=0: none
pub static CACHE_ROOT: LazyLock<Option<std::path::PathBuf>> = LazyLock::new(|| {
    if std::env::var("A64SIM_CACHE").as_deref() == Ok("0") {
        return None;
    }
    match std::env::var_os("A64SIM_CACHE_DIR") {
        Some(d) => Some(d.into()),
        None => Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(".cache/a64sim")),
    }
});

pub fn report_stats(h: &Host) {
    if std::env::var_os("A64SIM_STATS").is_none() {
        return;
    }
    let s = &h.stats;
    eprintln!("a64sim: {} batches ({} from the translation cache), {} blocks, {} guest instructions, {} bytes of wasm; \
               translate {:.1} ms, wasm compile {:.1} ms; {} dispatcher entries, {} host calls; {} unsupported blocks",
              s.batches, s.cached_batches, s.blocks, s.guest_insns, s.wasm_bytes, s.translate_ns as f64 / 1e6,
              s.compile_ns as f64 / 1e6, s.entries, s.svcs, h.unsupported.len());
    let (live, slots, free) = kernel::mach(h.sys.task).port_counts();
    eprintln!("a64sim: ports live={live} slots={slots} free={free}; guest thread records={}", h.sys.th.list.len());
    let ops: std::collections::BTreeSet<&str> = h.unsupported.values().map(String::as_str).collect();
    if !ops.is_empty() {
        eprintln!("a64sim: IR opcodes not lowered (in translated blocks, run or not): {}", ops.into_iter().collect::<Vec<_>>().join(" "));
    }
}

/// maps an image's segments at vmaddr + slide (file-backed, copy-on-write); returns its mach header's address
fn map_image(mem: Mem, arena: &mut mem::Arena, path: &str, img: &macho::Image, slide: u64) -> u64 {
    use std::os::fd::AsRawFd;
    let f = std::fs::File::open(path).unwrap_or_else(|e| die(format!("{path}: {e}")));
    let mut mh = 0;
    for s in &img.segments {
        let a = s.vmaddr.wrapping_add(slide);
        mem.zero_map(a, s.vmsize);
        if s.filesize > 0 {
            if !mem.map_file(a, s.filesize, f.as_raw_fd(), img.slice + s.fileoff) {
                die(format!("cannot map {path} {}", s.name));
            }
            let end = a + s.filesize;
            let page_end = mem::page_up(end);
            mem.bytes(end, (page_end - end) as usize).fill(0); // file bytes past the segment
            if s.vmsize > page_end - a {
                mem.zero_map(page_end, s.vmsize - (page_end - a));
            }
        }
        arena.regions.map(a, mem::page_up(s.vmsize), mem::Region {
            protection: s.initprot, max_protection: s.maxprot, external_pager: s.filesize > 0,
            object: sys::vm_file_object(f.as_raw_fd()), offset: img.slice + s.fileoff, ..mem::Region::anonymous(0)
        });
        if s.fileoff == 0 && s.filesize > 0 {
            mh = a;
        }
    }
    mh
}

fn commpage(mem: Mem) -> u32 {
    let base = 0xF_FFFF_C000u64;
    mem.zero_map(base, 0x4000);
    let ncpu = (std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8)).min(255) as u64;
    mem.write(base, b"commpage 64-bit\0");
    let caps: u64 = 0x20 | 0x100 | 0x400 | 0x2000 | 0x0100_0000 | 0x0200_0000 | 0x0400_0000 | (ncpu << 16);
    mem.w64(base + 0x10, caps);
    mem.write(base + 0x1e, &3u16.to_le_bytes());
    mem.w32(base + 0x20, caps as u32);
    mem.write(base + 0x22, &[ncpu as u8]);
    mem.write(base + 0x24, &[14, 14]);
    mem.write(base + 0x26, &64u16.to_le_bytes());
    mem.write(base + 0x34, &[ncpu as u8, ncpu as u8, ncpu as u8, 14]);
    mem.w64(base + 0x38, 8 << 30);
    mem.w32(base + 0x80, 0x1b58_8bb3); // CPUFAMILY_ARM_FIRESTORM_ICESTORM
    caps as u32
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (mut root, mut trace, mut exe, mut gargs, mut simhost) = (String::new(), false, String::new(), Vec::new(), false);
    let mut device = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--root" if exe.is_empty() => root = args.next().unwrap_or_else(|| die("--root <RuntimeRoot>")),
            "--device" if exe.is_empty() => device = Some(args.next().unwrap_or_else(|| die("--device <dir>"))),
            "--trace" if exe.is_empty() => trace = true,
            "--simhost" if exe.is_empty() => simhost = true,
            _ if exe.is_empty() => exe = a,
            _ => gargs.push(a),
        }
    }
    if root.is_empty() || exe.is_empty() {
        die("usage: a64sim --root <iOS simulator RuntimeRoot> [--device <dir>] [--simhost] [--trace] <arm64 executable> [args...]");
    }
    let exe = std::fs::canonicalize(&exe).unwrap_or_else(|e| die(format!("{exe}: {e}"))).display().to_string();
    let device = device.map(std::path::PathBuf::from).unwrap_or_else(|| {
        std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| die("no HOME: give --device <dir>")))
            .join(".local/share/a64sim/device")
    });
    match run(&root, &device, &exe, &gargs, trace, simhost) {
        // the first process's wait status: a64sim exits as it did
        Ok(st) => std::process::exit(if st & 0x7f == 0 { (st >> 8) & 0xff } else { 128 + (st & 0x7f) }),
        Err(e) => die(format!("{e:?}")),
    }
}

/// The simulated device: <dir>/data is its home (HOME, the shared resources directory, logs, tmp), created on first
/// use. Returns the environment CoreSimulator gives every process of a device (x86Sim: cli/libexec/mksimdevice.py),
/// as an iPhone 17 (x86Sim's default model, cli/lib/devicetypes-a64.json) on this runtime.
fn device_env(root: &str, dir: &std::path::Path) -> Result<Vec<String>> {
    let home = dir.join("data");
    for d in ["tmp", "Library/Preferences", "Library/Logs", "var/run", "var/mobile"] {
        std::fs::create_dir_all(home.join(d))?;
    }
    let home = std::fs::canonicalize(&home)?.display().to_string();
    let warn = format!("{home}/var/run/memory_warning_simulation");
    if !std::path::Path::new(&warn).exists() {
        std::fs::write(&warn, b"")?;
    }
    // ProductVersion / ProductBuildVersion of the runtime (an XML plist)
    let sv = std::fs::read_to_string(format!("{root}/System/Library/CoreServices/SystemVersion.plist")).unwrap_or_default();
    let key = |k: &str| -> String {
        sv.split(&format!("<key>{k}</key>")).nth(1).and_then(|r| r.split("<string>").nth(1))
            .and_then(|r| r.split("</string>").next()).unwrap_or("").to_string()
    };
    let (version, build) = (key("ProductVersion"), key("ProductBuildVersion"));
    let udid = "A64514A0-0000-4000-8000-000000000001";
    let boot = std::fs::metadata(dir).and_then(|m| m.modified()).ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    let mut env = vec![
        format!("HOME={home}"), format!("CFFIXED_USER_HOME={home}"), format!("TMPDIR={home}/tmp/"),
        format!("SIMULATOR_ROOT={root}"), format!("IPHONE_SIMULATOR_ROOT={root}"),
        format!("SIMULATOR_SHARED_RESOURCES_DIRECTORY={home}"), format!("IPHONE_SHARED_RESOURCES_DIRECTORY={home}"),
        format!("SIMULATOR_HOST_HOME={home}"), format!("SIMULATOR_LOG_ROOT={home}/Library/Logs"),
        format!("SIMULATOR_MEMORY_WARNINGS={warn}"),
        format!("PATH={root}/usr/bin:{root}/bin:{root}/usr/sbin:{root}/sbin"),
        "SIMULATOR_ARCHS=arm64".into(), format!("SIMULATOR_UDID={udid}"), "SIMULATOR_DEVICE_NAME=a64sim".into(),
        format!("SIMULATOR_RUNTIME_VERSION={version}"), format!("SIMULATOR_RUNTIME_BUILD_VERSION={build}"),
        "SIMULATOR_MODEL_IDENTIFIER=iPhone18,3".into(), "SIMULATOR_PRODUCT_CLASS=V57".into(),
        "SIMULATOR_MAINSCREEN_WIDTH=1206".into(), "SIMULATOR_MAINSCREEN_HEIGHT=2622".into(),
        "SIMULATOR_MAINSCREEN_SCALE=3.000000".into(), "SIMULATOR_MAINSCREEN_PITCH=460.000000".into(),
        "SIMULATOR_LEGACY_ASSET_SUFFIX=iphone".into(), format!("SIMULATOR_BOOT_TIME={boot}"),
        format!("SIMULATOR_VERSION_INFO=a64sim - Device: a64sim ({udid}) - Runtime: iOS {version} ({build})"),
        format!("XPC_SIMULATOR_LAUNCHD_NAME=com.apple.CoreSimulator.SimDevice.{udid}"),
        "LS_ENABLE_BUNDLE_LOCALIZATION_CACHING=1".into(), "IOSURFACE_REMOTE_EMULATED=1".into(),
        "X86SIM_NATIVE_CSOPS=1".into(),
    ];
    // the display and input x86Sim gives its devices (cli/libexec/mksimdevice.py): the device type's capabilities as
    // a plist for MobileGestalt (UIKit aborts without kMGArtworkDeviceIdiom), x86Sim's SimFramebuffer (QuartzCore
    // presents into its frame ring, read on the host by cli/libexec/fb2png.py) and SimulatorHID (backboardd's
    // touchscreen and buttons), both arm64 builds from host/ (built on Linux: build/mac-build-arm64-shims.sh)
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let caps = dir.join("capabilities.plist");
    if !caps.exists() {
        let json = repo.join("cli/lib/devicetype-iphone18,3.json");
        let ok = std::process::Command::new("python3")
            .args(["-c", "import json,plistlib,sys; c=json.load(open(sys.argv[1])); c.get('capabilities',{}).update({'always-on-time': False}) if 'always-on-time' in c.get('capabilities',{}) else None; plistlib.dump(c, open(sys.argv[2],'wb'))"])
            .arg(&json).arg(&caps).status().map_or(false, |s| s.success());
        if !ok {
            eprintln!("a64sim: no capabilities plist from {} (python3 needed)", json.display());
        }
    }
    if caps.exists() {
        env.push(format!("SIMULATOR_CAPABILITIES={}", std::fs::canonicalize(&caps)?.display()));
    }
    // FrontBoard kills an app whose scene takes over 10 s of wall-clock time to create or to answer an update
    // (0x8BADF00D "scene-create" / "scene-update watchdog transgression"). Translated code runs ~10x slower than
    // native, so SpringBoard (FrontBoard's host, defaults domain com.apple.springboard) gets 30x those allowances
    // through FrontBoard's own scale overrides: Settings needs ~36 s from tap to its first frame.
    let springboard = dir.join("data/Library/Preferences/com.apple.springboard.plist");
    let ok = std::process::Command::new("python3")
        .args(["-c", "import os,plistlib,sys\n\
p=sys.argv[1]\n\
d=plistlib.load(open(p,'rb')) if os.path.exists(p) else {}\n\
want={k:30.0 for k in ('FBLaunchWatchdogScaleOverride','FBLaunchWatchdogFirstPartyScaleOverride',\
'FBLaunchWatchdogResumeScaleOverride','DeviceSceneUpdateTimeLimitScale')}\n\
if any(d.get(k)!=v for k,v in want.items()): \
d.update(want); plistlib.dump(d,open(p+'.tmp','wb'),fmt=plistlib.FMT_BINARY); os.replace(p+'.tmp',p)"])
        .arg(&springboard).status().map_or(false, |s| s.success());
    if !ok {
        eprintln!("a64sim: cannot set FrontBoard's watchdog scales in {} (python3 needed)", springboard.display());
    }
    let fb = repo.join("host/simfb/arm64/SimFramebuffer.framework/SimFramebuffer");
    if fb.exists() {
        env.push(format!("SIMULATOR_FRAMEBUFFER_FRAMEWORK={}", std::fs::canonicalize(&fb)?.display()));
        env.push(format!("SIMFB_RING={}", std::fs::canonicalize(dir)?.join("simfb.ring").display()));
    }
    let hid = repo.join("host/simhid/arm64/SimulatorHID.framework");
    if hid.exists() {
        env.push(format!("SIMULATOR_HID_SYSTEM_MANAGER={}", std::fs::canonicalize(&hid)?.display()));
    }
    // Keep per-device host integrations in the environment launchd propagates to its children.
    for (name, value) in std::env::vars() {
        if let Some(key) = name.strip_prefix("A64SIM_DEVICE_ENV_").filter(|key| !key.is_empty()) {
            env.retain(|entry| entry.split_once('=').is_none_or(|(k, _)| k != key));
            env.push(format!("{key}={value}"));
        }
    }
    let identity = env.iter().find_map(|entry| entry.strip_prefix("SIMULATOR_UDID=")).expect("default device UDID");
    kernel::mach(0).iokit.configure(identity);
    Ok(env)
}

/// starts the program as the first process (a64sim's own pid) and runs it on this thread; returns its wait status
fn run(root: &str, device: &std::path::Path, exe: &str, gargs: &[String], trace: bool, simhost: bool) -> Result<i32> {
    let mut cfg = Config::new();
    cfg.wasm_memory64(true).wasm_tail_call(true).wasm_simd(true);
    crate::vm::configure(&mut cfg)?;
    let engine = Engine::new(&cfg)?;
    let _ = proc::BOOT.set(proc::Boot { root: root.to_string(), trace, engine });
    // the device's environment (libsystem_featureflags aborts without SIMULATOR_ROOT and
    // SIMULATOR_SHARED_RESOURCES_DIRECTORY); LANG from a64sim's own
    let mut env = device_env(root, device)?;
    if let Ok(v) = std::env::var("LANG") {
        env.push(format!("LANG={v}"));
    }
    let task = std::process::id();
    kernel::proc_add(task, kernel::Proc { parent: 1, path: exe.to_string(), ..Default::default() }, true);
    kernel::start_waitgraph();
    let bootstrap = simhost.then(|| (0, kernel::mach(0).service_port(mach::Service::SimHost)));
    let mut argv = vec![exe.to_string()];
    argv.extend(gargs.iter().cloned());
    if simhost {
        // CoreSimulator's part of starting launchd_sim (x86Sim host/simhost): the holding-tank child it reaps (here
        // a process that already ended) and, without arguments, the device's bootstrap plist
        let tank = kernel::new_pid();
        kernel::proc_add(tank, kernel::Proc { parent: task, path: "holding tank".into(), status: Some(0), ..Default::default() }, false);
        env.push(format!("XPC_SIMULATOR_HOLDING_TANK_HACK={tank}"));
        if gargs.is_empty() {
            argv.push(launchd_bootstrap(root, device, &env)?);
        }
    }
    Ok(proc::process_main(proc::Start { task, exe: exe.to_string(), argv, env, fds: Default::default(), bootstrap }))
}

/// writes <device>/data/var/run/launchd_bootstrap.plist as CoreSimulator does (x86Sim cli/libexec/mksimdevice.py):
/// the environment of launchd_sim and of its jobs, and where the device's jobs are (<device>/LaunchDaemons and
/// LaunchAngels: the runtime's plists of the labels in $A64SIM_JOBS, comma-separated); returns its path
fn launchd_bootstrap(root: &str, device: &std::path::Path, env: &[String]) -> Result<String> {
    let device = std::fs::canonicalize(device)?;
    let (daemons, angels) = (device.join("LaunchDaemons"), device.join("LaunchAngels"));
    for d in [&daemons, &angels] {
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir_all(d)?;
    }
    for label in std::env::var("A64SIM_JOBS").unwrap_or_default().split(',').filter(|l| !l.is_empty()) {
        // label=program: a RunAtLoad job of a host-built guest program (x86Sim's host/openurl: app install / launch
        // requests), as mksimdevice.py's test jobs. xpcproxy_sim prefixes the path with the runtime root (after
        // resolving its symlinks), so the path climbs back out of it.
        if let Some((label, program)) = label.split_once('=') {
            let depth = std::fs::canonicalize(root)?.components().count() - 1;
            let program = "/..".repeat(depth) + &std::fs::canonicalize(program)?.display().to_string();
            let log = esc(&device.join(format!("data/var/log/{label}.log")).display().to_string());
            std::fs::write(daemons.join(format!("{label}.plist")), format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
                 \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key>\
                 <string>{}</string><key>ProgramArguments</key><array><string>{}</string></array><key>RunAtLoad</key>\
                 <true/><key>StandardOutPath</key><string>{log}</string><key>StandardErrorPath</key><string>{log}</string>\
                 </dict></plist>\n", esc(label), esc(&program)))?;
            continue;
        }
        let (src, dst) = [("LaunchDaemons", &daemons), ("LaunchAngels", &angels)].into_iter()
            .map(|(d, to)| (format!("{root}/System/Library/{d}/{label}.plist"), to))
            .find(|(p, _)| std::path::Path::new(p).exists())
            .ok_or_else(|| format_err!("A64SIM_JOBS: no plist for {label} in the runtime"))?;
        std::fs::copy(&src, dst.join(format!("{label}.plist")))?;
    }
    fn esc(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }
    // SimulatorSupport mirrors the host's dynamic store. As mksimdevice.py does, run the runtime's own configd
    // without plugins under the host service name, so its notification keys are served by a real daemon.
    let host_configd = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
        <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
        <plist version=\"1.0\"><dict><key>Label</key><string>com.x86sim.host-configd</string>\
        <key>ProgramArguments</key><array><string>/usr/libexec/configd_sim</string><string>-b</string></array>\
        <key>EnvironmentVariables</key><dict><key>SCD_SERVER</key><string>com.apple.SystemConfiguration.configd</string></dict>\
        <key>MachServices</key><dict><key>com.apple.SystemConfiguration.configd</key><true/></dict></dict></plist>\n";
    std::fs::write(daemons.join("com.x86sim.host-configd.plist"), host_configd)?;
    let dict = |vars: &mut dyn Iterator<Item = &String>| -> String {
        let mut s = String::from("<dict>");
        for v in vars {
            if let Some((k, val)) = v.split_once('=') {
                s += &format!("<key>{}</key><string>{}</string>", esc(k), esc(val));
            }
        }
        s + "</dict>"
    };
    // as CoreSimulator's: HOME, CFFIXED_USER_HOME and TMPDIR are only defaults for the jobs (an app's own win), in
    // ChildDefaults; the rest is forced on every job (Child)
    const DEFAULTS: [&str; 3] = ["HOME=", "CFFIXED_USER_HOME=", "TMPDIR="];
    let child = dict(&mut env.iter().filter(|v| !DEFAULTS.iter().any(|k| v.starts_with(k))));
    let defaults = dict(&mut env.iter().filter(|v| DEFAULTS.iter().any(|k| v.starts_with(k))));
    let me = dict(&mut env.iter());
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\
         <key>AbortOnUnknownIPC</key><true/><key>CrashOnSIGTERMTimeout</key><false/><key>ExtensionWatchdog</key>\
         <integer>0</integer><key>LogServiceLifecycle</key><true/><key>LogToFlatFile</key><true/>\
         <key>RequireDomainBinding</key><true/><key>SIGTERMTimeout</key><integer>3</integer><key>UseGuardMalloc</key>\
         <false/><key>Bootstrap</key><dict><key>BinaryOrderPreference</key><string>arm64</string>\
         <key>CheckedAllocationsPosixSpawnFlagsGlobal</key><false/><key>Child</key>{child}<key>ChildDefaults</key>\
         {defaults}<key>Self</key>{me}<key>Paths</key><array><string>{}</string><string>{}</string></array>\
         <key>SimulatorRuntimeRoot</key><string>{}</string></dict></dict></plist>\n",
        esc(&daemons.display().to_string()), esc(&angels.display().to_string()), esc(root));
    let path = device.join("data/var/run/launchd_bootstrap.plist");
    std::fs::write(&path, plist)?;
    Ok(path.display().to_string())
}
