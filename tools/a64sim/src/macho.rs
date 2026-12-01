//! Mach-O pieces the loader needs: segments and entry point of an image file, export tries (read and write), images
//! of the dyld shared cache, and the stub dylibs that stand in for the host's libsystem_kernel/platform/pthread
//! (the iOS simulator cache only has header-only placeholders for them; on a Mac dyld_sim loads the host's).
//! The stub builder follows x86Sim's linux/arm64jit/stubdylib.cpp.

use std::collections::BTreeMap;

pub const LC_SEGMENT_64: u32 = 0x19;
pub const LC_UNIXTHREAD: u32 = 0x5;
pub const LC_MAIN: u32 = 0x8000_0028;
pub const LC_DYLD_EXPORTS_TRIE: u32 = 0x8000_0033;
const CPU_ARM64: u32 = 0x0100_000c;

fn u32at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn name16(b: &[u8], o: usize) -> String {
    let s = &b[o..o + 16];
    String::from_utf8_lossy(&s[..s.iter().position(|&c| c == 0).unwrap_or(16)]).into_owned()
}

#[derive(Debug, Clone)]
pub struct Segment {
    pub name: String,
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub maxprot: u32,
    pub initprot: u32,
}

#[derive(Debug, Clone)]
pub struct Image {
    pub slice: u64, // file offset of the arm64 slice
    pub segments: Vec<Segment>,
    pub unixthread_pc: Option<u64>,
    pub main_off: Option<u64>,
}

impl Image {
    pub fn lo(&self) -> u64 {
        self.segments.iter().map(|s| s.vmaddr).min().unwrap_or(0)
    }
    pub fn hi(&self) -> u64 {
        self.segments.iter().map(|s| s.vmaddr + s.vmsize).max().unwrap_or(0)
    }
}

/// header + load commands of an arm64 (thin or fat) Mach-O file
pub fn parse(file: &[u8]) -> Result<Image, String> {
    let mut slice = 0u64;
    if file.len() >= 8 && u32::from_be_bytes(file[0..4].try_into().unwrap()) == 0xcafe_babe {
        let n = u32::from_be_bytes(file[4..8].try_into().unwrap()) as usize;
        let mut found = false;
        for i in 0..n {
            let e = 8 + 20 * i;
            if u32::from_be_bytes(file[e..e + 4].try_into().unwrap()) == CPU_ARM64 {
                slice = u32::from_be_bytes(file[e + 8..e + 12].try_into().unwrap()) as u64;
                found = true;
            }
        }
        if !found {
            return Err("fat file without an arm64 slice".into());
        }
    }
    let h = &file[slice as usize..];
    if u32at(h, 0) != 0xfeed_facf || u32at(h, 4) != CPU_ARM64 {
        return Err("not an arm64 Mach-O".into());
    }
    if u32at(h, 8) & 0xff == 2 {
        return Err("arm64e is not supported".into());
    }
    let mut img = Image { slice, segments: vec![], unixthread_pc: None, main_off: None };
    let ncmds = u32at(h, 16);
    let mut lc = 32usize;
    for _ in 0..ncmds {
        let (cmd, size) = (u32at(h, lc), u32at(h, lc + 4) as usize);
        match cmd {
            LC_SEGMENT_64 => {
                let s = Segment {
                    name: name16(h, lc + 8),
                    vmaddr: u64at(h, lc + 24),
                    vmsize: u64at(h, lc + 32),
                    fileoff: u64at(h, lc + 40),
                    filesize: u64at(h, lc + 48),
                    maxprot: u32at(h, lc + 56),
                    initprot: u32at(h, lc + 60),
                };
                if !(s.initprot == 0 && s.filesize == 0) {
                    img.segments.push(s);
                }
            }
            LC_UNIXTHREAD => img.unixthread_pc = Some(u64at(h, lc + 16 + 32 * 8)), // ARM_THREAD_STATE64 pc
            LC_MAIN => img.main_off = Some(u64at(h, lc + 8)),
            _ => {}
        }
        lc += size;
    }
    Ok(img)
}

// ---- export tries ------------------------------------------------------------------------------------------------

fn uleb(b: &[u8], p: &mut usize) -> u64 {
    let (mut r, mut s) = (0u64, 0);
    loop {
        let c = b[*p];
        *p += 1;
        r |= ((c & 0x7f) as u64) << s;
        s += 7;
        if c < 0x80 {
            return r;
        }
    }
}
fn put_uleb(o: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut c = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            c |= 0x80;
        }
        o.push(c);
        if v == 0 {
            break;
        }
    }
}
fn uleb_len(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

/// every export of a trie: name -> image offset (None for re-exports)
pub fn read_trie(t: &[u8]) -> BTreeMap<String, Option<u64>> {
    fn walk(t: &[u8], p: usize, prefix: &mut Vec<u8>, out: &mut BTreeMap<String, Option<u64>>, depth: usize) {
        if p >= t.len() || depth > 512 {
            return;
        }
        let mut q = p;
        let ts = uleb(t, &mut q) as usize;
        if ts != 0 {
            let mut r = q;
            let flags = uleb(t, &mut r);
            let v = if flags & 8 != 0 { None } else { Some(uleb(t, &mut r)) };
            out.insert(String::from_utf8_lossy(prefix).into_owned(), v);
        }
        q += ts;
        let n = t[q];
        q += 1;
        for _ in 0..n {
            let len = t[q..].iter().position(|&c| c == 0).unwrap();
            let s = t[q..q + len].to_vec();
            q += len + 1;
            let off = uleb(t, &mut q) as usize;
            let keep = prefix.len();
            prefix.extend_from_slice(&s);
            walk(t, off, prefix, out, depth + 1);
            prefix.truncate(keep);
        }
    }
    let mut out = BTreeMap::new();
    walk(t, 0, &mut Vec::new(), &mut out, 0);
    out
}

/// a trie of (name, value) regular exports
pub fn write_trie(entries: &[(String, u64)]) -> Vec<u8> {
    struct Node {
        term: Option<u64>,
        edges: Vec<(Vec<u8>, usize)>,
        offset: usize,
    }
    let mut v: Vec<(Vec<u8>, u64)> = entries.iter().map(|(n, x)| (n.as_bytes().to_vec(), *x)).collect();
    v.sort();
    let mut nodes: Vec<Node> = Vec::new();
    fn build(v: &[(Vec<u8>, u64)], mut lo: usize, hi: usize, depth: usize, nodes: &mut Vec<Node>) -> usize {
        let id = nodes.len();
        nodes.push(Node { term: None, edges: vec![], offset: 0 });
        if lo < hi && v[lo].0.len() == depth {
            nodes[id].term = Some(v[lo].1);
            lo += 1;
        }
        while lo < hi {
            let c = v[lo].0[depth];
            let mut j = lo;
            while j < hi && v[j].0[depth] == c {
                j += 1;
            }
            let (a, b) = (&v[lo].0, &v[j - 1].0);
            let mut l = depth;
            while l < a.len() && l < b.len() && a[l] == b[l] {
                l += 1;
            }
            let label = a[depth..l].to_vec();
            let child = build(v, lo, j, l, nodes);
            nodes[id].edges.push((label, child));
            lo = j;
        }
        id
    }
    build(&v, 0, v.len(), 0, &mut nodes);
    // preorder = creation order; offsets depend on uleb sizes of other offsets: iterate to a fixpoint
    loop {
        let mut changed = false;
        let mut off = 0;
        for i in 0..nodes.len() {
            if nodes[i].offset != off {
                nodes[i].offset = off;
                changed = true;
            }
            let ts = nodes[i].term.map_or(0, |x| 1 + uleb_len(x));
            off += uleb_len(ts as u64) + ts + 1;
            for (l, c) in &nodes[i].edges {
                off += l.len() + 1 + uleb_len(nodes[*c].offset as u64);
            }
        }
        if !changed {
            break;
        }
    }
    let mut out = Vec::new();
    for n in &nodes {
        match n.term {
            Some(x) => {
                put_uleb(&mut out, (1 + uleb_len(x)) as u64);
                put_uleb(&mut out, 0);
                put_uleb(&mut out, x);
            }
            None => out.push(0),
        }
        out.push(n.edges.len() as u8);
        for (l, c) in &n.edges {
            out.extend_from_slice(l);
            out.push(0);
            put_uleb(&mut out, nodes[*c].offset as u64);
        }
    }
    while out.len() % 8 != 0 {
        out.push(0);
    }
    out
}

// ---- the dyld shared cache -----------------------------------------------------------------------------------------

/// the cache's files (main + .01, .02, ...) read through mmap, for looking up its images
pub struct Cache {
    files: Vec<&'static [u8]>,
}

impl Cache {
    pub fn open(path: &str) -> Result<Cache, String> {
        let mut files = Vec::new();
        for i in 0..16 {
            let p = if i == 0 { path.to_string() } else { format!("{path}.{i:02}") };
            let Ok(f) = std::fs::File::open(&p) else { break };
            let len = f.metadata().map_err(|e| e.to_string())?.len() as usize;
            use std::os::fd::AsRawFd;
            let m = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, f.as_raw_fd(), 0) };
            if m == libc::MAP_FAILED {
                return Err(format!("cannot map {p}"));
            }
            files.push(unsafe { std::slice::from_raw_parts(m as *const u8, len) });
        }
        if files.is_empty() {
            return Err(format!("cannot open the shared cache {path}"));
        }
        Ok(Cache { files })
    }
    pub fn platform(&self) -> u32 {
        u32at(self.files[0], 0xd8)
    }
    /// bytes at a cache address
    pub fn at(&self, addr: u64) -> Option<&'static [u8]> {
        for f in &self.files {
            let (mo, mc) = (u32at(f, 0x10) as usize, u32at(f, 0x14) as usize);
            for i in 0..mc {
                let m = mo + 32 * i;
                let (a, sz, fo) = (u64at(f, m), u64at(f, m + 8), u64at(f, m + 16));
                if addr >= a && addr < a + sz {
                    return Some(&f[(fo + addr - a) as usize..]);
                }
            }
        }
        None
    }
    /// load address of the image with this install path
    pub fn image(&self, path: &str) -> Option<u64> {
        let h = self.files[0];
        let (io, ic) = (u32at(h, 0x1c0) as usize, u32at(h, 0x1c4) as usize);
        (0..ic).find_map(|i| {
            let e = io + 32 * i;
            let po = u32at(h, e + 24) as usize;
            let n = h[po..].iter().position(|&c| c == 0)?;
            (&h[po..po + n] == path.as_bytes()).then(|| u64at(h, e))
        })
    }
    /// the export trie of the image at addr: name -> absolute address (None: re-export)
    pub fn exports(&self, addr: u64) -> Result<BTreeMap<String, Option<u64>>, String> {
        let mh = self.at(addr).ok_or("image header not in the cache")?;
        let ncmds = u32at(mh, 16);
        let (mut le, mut toff, mut tsize, mut lc) = (0u64, 0u32, 0u32, 32usize);
        for _ in 0..ncmds {
            let (cmd, size) = (u32at(mh, lc), u32at(mh, lc + 4) as usize);
            if cmd == LC_SEGMENT_64 && name16(mh, lc + 8) == "__LINKEDIT" {
                le = u64at(mh, lc + 24) - u64at(mh, lc + 40);
            }
            if cmd == LC_DYLD_EXPORTS_TRIE {
                toff = u32at(mh, lc + 8);
                tsize = u32at(mh, lc + 12);
            }
            lc += size;
        }
        if tsize == 0 {
            return Err("no export trie".into());
        }
        let t = &self.at(le + toff as u64).ok_or("trie not in the cache")?[..tsize as usize];
        Ok(read_trie(t).into_iter().map(|(k, v)| (k, v.map(|o| o + addr))).collect())
    }
}

// ---- stub dylibs ---------------------------------------------------------------------------------------------------

/// Guest helpers use the current thread's TSD and lock word directly. Every body is followed by the
/// original svc/ret pair; contention, bounds checks and unsupported QoS values take that fallback.
fn fast_stub(name: &str) -> &'static [u32] {
    match name.trim_start_matches('_') {
        "os_unfair_lock_lock" | "os_unfair_lock_lock_with_options" | "os_nospin_lock_lock" => &[
            0xd53bd069, // mrs x9, tpidrro_el0
            0xb940192a, // ldr w10, [x9, #24]: owner port
            0x5280000b, // mov w11, #0
            0x88ebfc0a, // casal w11, w10, [x0]: publish the owner atomically
            0x3500006b, // cbnz w11, fallback (held or contended)
            0x52800000, // mov w0, #0
            0xd65f03c0, // ret
        ],
        "os_unfair_lock_unlock" | "os_nospin_lock_unlock" => &[
            0xd53bd069, // mrs x9, tpidrro_el0
            0xb940192a, // ldr w10, [x9, #24]: owner port, without UNFAIR_WAITERS
            0x2a0a03eb, // mov w11, w10
            0x88abfc1f, // casl w11, wzr, [x0]: only an uncontended owner can release here
            0x6b0a017f, // cmp w11, w10
            0x54000061, // b.ne fallback (host must wake any blocked waiter)
            0x52800000, // mov w0, #0
            0xd65f03c0, // ret
        ],
        "os_unfair_lock_trylock" => &[
            0xd53bd069, // mrs x9, tpidrro_el0
            0xb940192a, // ldr w10, [x9, #24]
            0x5280000b, // mov w11, #0
            0x88ebfc0a, // casal w11, w10, [x0]
            0x3500006b, // cbnz w11, fallback (including pending host waiters)
            0x52800020, // mov w0, #1
            0xd65f03c0, // ret
        ],
        "pthread_getspecific" => &[
            0xf10c001f, // cmp x0, #768
            0x54000082, // b.hs fallback
            0xd53bd069, // mrs x9, tpidrro_el0
            0xf8607920, // ldr x0, [x9, x0, lsl #3]
            0xd65f03c0, // ret
        ],
        "pthread_setspecific_static" => &[
            0xf104001f, // cmp x0, #256
            0x540000a2, // b.hs fallback
            0xd53bd069, // mrs x9, tpidrro_el0
            0xf8207921, // str x1, [x9, x0, lsl #3]
            0x52800000, // mov w0, #0
            0xd65f03c0, // ret
        ],
        "pthread_qos_class_encode" => &[
            0x31003c3f, // cmn w1, #15
            0x5400044b, // b.lt fallback
            0x7100003f, // cmp w1, #0
            0x5400040c, // b.gt fallback
            0x92681c49, // and x9, x2, #0xff000000
            0x5100042a, // sub w10, w1, #1
            0x12001d4a, // and w10, w10, #0xff
            0xaa0a0129, // orr x9, x9, x10
            0x7100141f, 0x540001c0, // cmp w0, #5; b.eq qos_maintenance
            0x7100241f, 0x540001c0, // cmp w0, #9; b.eq qos_background
            0x7100441f, 0x540001c0, // cmp w0, #17; b.eq qos_utility
            0x7100541f, 0x540001c0, // cmp w0, #21; b.eq qos_default
            0x7100641f, 0x540001c0, // cmp w0, #25; b.eq qos_user_initiated
            0x7100841f, 0x540001c0, // cmp w0, #33; b.eq qos_user_interactive
            0x350001e0, // cbnz w0, fallback
            0x92681d20, 0xd65f03c0, // unspecified: return flags without a relative priority
            0xb2780120, 0xd65f03c0, // orr x0, x9, #0x100; ret
            0xb2770120, 0xd65f03c0, // orr x0, x9, #0x200; ret
            0xb2760120, 0xd65f03c0, // orr x0, x9, #0x400; ret
            0xb2750120, 0xd65f03c0, // orr x0, x9, #0x800; ret
            0xb2740120, 0xd65f03c0, // orr x0, x9, #0x1000; ret
            0xb2730120, 0xd65f03c0, // orr x0, x9, #0x2000; ret
        ],
        "pthread_qos_class_decode" => &[
            0xd3485409, // ubfx x9, x0, #8, #14
            0xb4000189, // cbz x9, unspecified
            0xdac0012a, // rbit x10, x9
            0xdac0114a, // clz x10, x10
            0xf100195f, // cmp x10, #6
            0x54000262, // b.hs fallback
            0xd28120ab, 0xf2a2a22b, 0xf2c4232b, // x11 = packed classes 0x211915110905
            0xd37df14a, // lsl x10, x10, #3
            0x9aca256a, // lsrv x10, x11, x10
            0x12001d4a, // and w10, w10, #0xff
            0x14000003, // b store
            0x5280000a, // unspecified: mov w10, #0
            0xb2401c00, // orr x0, x0, #0xff: unspecified relative priority decodes to zero
            0xb4000081, // store: cbz x1, flags
            0x13001c09, // sxtb w9, w0
            0x11000529, // add w9, w9, #1
            0xb9000029, // str w9, [x1]
            0xb4000062, // flags: cbz x2, done
            0x92681c09, // and x9, x0, #0xff000000
            0xf9000049, // str x9, [x2]
            0x2a0a03e0, // done: mov w0, w10
            0xd65f03c0, // ret
        ],
        _ => &[],
    }
}

/// An MH_DYLIB for `install`: guest helper bodies and svc/ret fallbacks in __TEXT, data bytes in __DATA.
/// `funcs`: (name, thunk index); `data`: (name, initial bytes). `platform`: the cache's (7 = iOS simulator).
pub fn stub_dylib(install: &str, funcs: &[(String, u32)], data: &[(String, Vec<u8>)], platform: u32) -> Vec<u8> {
    const PAGE: u64 = 0x4000;
    const CODE: u64 = 0x1000;
    let mut code: Vec<u32> = Vec::new();
    let mut entries: Vec<(String, u64)> = Vec::new();
    for (name, idx) in funcs {
        entries.push((name.clone(), CODE + 4 * code.len() as u64));
        code.extend_from_slice(fast_stub(name));
        code.push(0xd400_0001 | (idx << 5)); // svc #idx
        code.push(0xd65f_03c0); // ret
    }
    let text_size = (CODE + 4 * code.len() as u64 + PAGE - 1) & !(PAGE - 1);
    let mut dseg: Vec<u8> = Vec::new();
    for (name, bytes) in data {
        while dseg.len() % 16 != 0 {
            dseg.push(0);
        }
        entries.push((name.clone(), text_size + dseg.len() as u64));
        dseg.extend_from_slice(bytes);
    }
    let data_size = ((dseg.len() as u64 + PAGE - 1) & !(PAGE - 1)).max(PAGE);
    let trie = write_trie(&entries);
    let le_off = text_size + data_size;
    let str_off = le_off + trie.len() as u64;
    let le_size = trie.len() as u64 + 8;
    let mut f = vec![0u8; (le_off + le_size) as usize];
    let mut cmds: Vec<u8> = Vec::new();
    let mut ncmds = 0u32;
    let mut add = |c: Vec<u8>| {
        cmds.extend_from_slice(&c);
        ncmds += 1;
    };
    let seg = |name: &str, vm: u64, vms: u64, fo: u64, fs: u64, prot: u32, nsects: u32| -> Vec<u8> {
        let mut c = Vec::new();
        c.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        c.extend_from_slice(&((72 + 80 * nsects) as u32).to_le_bytes());
        let mut n = [0u8; 16];
        n[..name.len()].copy_from_slice(name.as_bytes());
        c.extend_from_slice(&n);
        for v in [vm, vms, fo, fs] {
            c.extend_from_slice(&v.to_le_bytes());
        }
        c.extend_from_slice(&prot.to_le_bytes());
        c.extend_from_slice(&prot.to_le_bytes());
        c.extend_from_slice(&nsects.to_le_bytes());
        c.extend_from_slice(&0u32.to_le_bytes());
        c
    };
    {
        let mut t = seg("__TEXT", 0, text_size, 0, text_size, 5, 1);
        let mut s = [0u8; 80];
        s[..6].copy_from_slice(b"__text");
        s[16..22].copy_from_slice(b"__TEXT");
        s[32..40].copy_from_slice(&CODE.to_le_bytes());
        s[40..48].copy_from_slice(&(4 * code.len() as u64).to_le_bytes());
        s[48..52].copy_from_slice(&(CODE as u32).to_le_bytes());
        s[52..56].copy_from_slice(&2u32.to_le_bytes());
        s[64..68].copy_from_slice(&0x8000_0400u32.to_le_bytes()); // pure + some instructions
        t.extend_from_slice(&s);
        add(t);
    }
    add(seg("__DATA", text_size, data_size, text_size, data_size, 3, 0));
    add(seg("__LINKEDIT", le_off, (le_size + PAGE - 1) & !(PAGE - 1), le_off, le_size, 1, 0));
    {
        let padded = (install.len() + 8) & !7;
        let mut c = Vec::new();
        c.extend_from_slice(&0xdu32.to_le_bytes()); // LC_ID_DYLIB
        c.extend_from_slice(&((24 + padded) as u32).to_le_bytes());
        for v in [24u32, 1, 0x10000, 0x10000] {
            c.extend_from_slice(&v.to_le_bytes());
        }
        let mut s = install.as_bytes().to_vec();
        s.resize(padded, 0);
        c.extend_from_slice(&s);
        add(c);
    }
    {
        let mut c = Vec::new();
        for v in [LC_DYLD_EXPORTS_TRIE, 16, le_off as u32, trie.len() as u32] {
            c.extend_from_slice(&v.to_le_bytes());
        }
        add(c);
    }
    {
        let mut c = Vec::new();
        for v in [0x2u32, 24, str_off as u32, 0, str_off as u32, 8] {
            // LC_SYMTAB, no symbols
            c.extend_from_slice(&v.to_le_bytes());
        }
        add(c);
    }
    {
        let mut c = vec![0u8; 80]; // LC_DYSYMTAB, empty
        c[0..4].copy_from_slice(&0xbu32.to_le_bytes());
        c[4..8].copy_from_slice(&80u32.to_le_bytes());
        add(c);
    }
    {
        let mut c = Vec::new();
        c.extend_from_slice(&0x1bu32.to_le_bytes()); // LC_UUID
        c.extend_from_slice(&24u32.to_le_bytes());
        let mut u = [0u8; 16];
        for (k, b) in install.bytes().enumerate() {
            u[k % 16] ^= b.wrapping_mul(31).wrapping_add(k as u8);
        }
        u[6] = (u[6] & 0x0f) | 0x40;
        c.extend_from_slice(&u);
        add(c);
    }
    {
        let mut c = Vec::new();
        for v in [0x32u32, 24, platform, 0x1b0000, 0x1b0000, 0] {
            // LC_BUILD_VERSION
            c.extend_from_slice(&v.to_le_bytes());
        }
        add(c);
    }
    assert!(32 + cmds.len() <= CODE as usize, "stub dylib header overflow");
    let hdr: [u32; 8] = [0xfeed_facf, CPU_ARM64, 0, 6 /* MH_DYLIB */, ncmds, cmds.len() as u32,
                         0x1 | 0x4 | 0x80 | 0x100000 /* NOUNDEFS DYLDLINK TWOLEVEL NO_REEXPORTED_DYLIBS */, 0];
    for (i, v) in hdr.iter().enumerate() {
        f[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
    }
    f[32..32 + cmds.len()].copy_from_slice(&cmds);
    for (i, w) in code.iter().enumerate() {
        let o = CODE as usize + 4 * i;
        f[o..o + 4].copy_from_slice(&w.to_le_bytes());
    }
    f[text_size as usize..text_size as usize + dseg.len()].copy_from_slice(&dseg);
    f[le_off as usize..le_off as usize + trie.len()].copy_from_slice(&trie);
    f[str_off as usize] = b' ';
    f
}
