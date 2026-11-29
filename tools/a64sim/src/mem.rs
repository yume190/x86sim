//! Guest memory: one wasm memory64 of 64 GB where guest address g is linear address g (abi.h, abi::dyn). The host
//! touches it through the raw base pointer (the memory never grows or moves). Files are mapped into it with the
//! host's mmap(MAP_FIXED) over the memory's own pages, so the multi-GB dyld shared cache costs only the pages the guest
//! touches. Guest protections are not enforced: every page stays read-write for the translated code.

use std::ffi::CStr;

pub const WINDOW_LO: u64 = 0x1_0000_0000;
pub const WINDOW_HI: u64 = 0x10_0000_0000;
pub const PAGE: u64 = 0x4000;
/// where anonymous mappings, stacks and our own guest-visible objects go: above the dyld cache window
const ARENA_LO: u64 = 0x3_0000_0000;
const ARENA_HI: u64 = 0xF_0000_0000;

pub fn page_up(v: u64) -> u64 {
    (v + PAGE - 1) & !(PAGE - 1)
}

#[derive(Clone, Copy)]
pub struct Mem {
    pub base: *mut u8,
}
unsafe impl Send for Mem {}
unsafe impl Sync for Mem {}

pub struct Arena {
    next: u64,
}
impl Arena {
    pub fn new() -> Self {
        Arena { next: ARENA_LO }
    }
    /// fresh, zeroed, page-aligned guest memory (never reused)
    pub fn alloc(&mut self, mem: Mem, size: u64) -> u64 {
        let size = page_up(size.max(1));
        let a = self.next;
        assert!(a + size <= ARENA_HI, "guest arena exhausted");
        self.next = a + size + PAGE; // a gap page between allocations
        mem.zero_map(a, size);
        a
    }
}

impl Mem {
    pub fn ptr(&self, a: u64) -> *mut u8 {
        unsafe { self.base.add((a & 0x00ff_ffff_ffff_ffff) as usize) }
    }
    pub fn r64(&self, a: u64) -> u64 {
        unsafe { (self.ptr(a) as *const u64).read_unaligned() }
    }
    pub fn r32(&self, a: u64) -> u32 {
        unsafe { (self.ptr(a) as *const u32).read_unaligned() }
    }
    pub fn r8(&self, a: u64) -> u8 {
        unsafe { *self.ptr(a) }
    }
    pub fn w64(&self, a: u64, v: u64) {
        unsafe { (self.ptr(a) as *mut u64).write_unaligned(v) }
    }
    pub fn w32(&self, a: u64, v: u32) {
        unsafe { (self.ptr(a) as *mut u32).write_unaligned(v) }
    }
    pub fn bytes(&self, a: u64, n: usize) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.ptr(a), n) }
    }
    pub fn write(&self, a: u64, b: &[u8]) {
        self.bytes(a, b.len()).copy_from_slice(b);
    }
    pub fn cstr(&self, a: u64) -> String {
        if a == 0 {
            return "(null)".into();
        }
        unsafe { CStr::from_ptr(self.ptr(a) as *const libc::c_char) }.to_string_lossy().into_owned()
    }
    /// NUL-terminated copy at a fresh arena address
    pub fn put_cstr(&self, arena: &mut Arena, s: &str) -> u64 {
        let a = arena.alloc(*self, s.len() as u64 + 1);
        self.write(a, s.as_bytes());
        a
    }
    /// replace [a, a + n) with zero-filled anonymous memory (drops any file mapping there)
    pub fn zero_map(&self, a: u64, n: u64) {
        let (a0, n0) = (a & !(PAGE - 1), page_up(a + n) - (a & !(PAGE - 1)));
        let p = unsafe {
            libc::mmap(self.ptr(a0) as *mut _, n0 as usize, libc::PROT_READ | libc::PROT_WRITE,
                       libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED, -1, 0)
        };
        assert!(p != libc::MAP_FAILED, "zero_map {a:#x}+{n:#x}");
    }
    /// map n bytes of host file fd at offset off to guest address a (page-aligned), copy-on-write
    pub fn map_file(&self, a: u64, n: u64, fd: i32, off: u64) -> bool {
        if a % PAGE != 0 || off % PAGE != 0 {
            return false;
        }
        let p = unsafe {
            libc::mmap(self.ptr(a) as *mut _, page_up(n) as usize, libc::PROT_READ | libc::PROT_WRITE,
                       libc::MAP_PRIVATE | libc::MAP_FIXED, fd, off as libc::off_t)
        };
        p != libc::MAP_FAILED
    }
}
