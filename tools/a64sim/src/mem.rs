//! Guest memory: one wasm memory64 of 64 GB where guest address g is linear address g (abi.h, abi::dyn). The host
//! touches it through the raw base pointer (the memory never grows or moves). Files are mapped into it with the
//! host's mmap(MAP_FIXED) over the memory's own pages, so the multi-GB dyld shared cache costs only the pages the guest
//! touches. Guest protections are not enforced: every page stays read-write for the translated code.

use std::ffi::CStr;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering}};

#[derive(Default)]
struct ObjectState {
    references: AtomicU32,
    shared: AtomicBool,
}

/// A named-memory reference follows its Mach port, including transfers to another task.
pub struct ObjectName {
    pub object: u128,
    state: Arc<ObjectState>,
}

impl Clone for ObjectName {
    fn clone(&self) -> Self {
        self.state.references.fetch_add(1, Ordering::Release);
        Self { object: self.object, state: self.state.clone() }
    }
}

impl Drop for ObjectName {
    fn drop(&mut self) { self.state.references.fetch_sub(1, Ordering::Release); }
}

impl ObjectName {
    pub fn shared(&self) -> bool { self.state.shared.load(Ordering::Acquire) }
}

/// Guest VM attributes stay separate from host mmap protections: translated code can still access every page.
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub end: u64,
    pub protection: u32,
    pub max_protection: u32,
    pub inheritance: u32,
    pub user_tag: u32,
    pub share_mode: u8,
    pub external_pager: bool,
    pub object: u128,
    pub offset: u64,
}

impl Region {
    pub fn anonymous(tag: u32) -> Self {
        Self { end: 0, protection: 3, max_protection: 7, inheritance: 1, user_tag: tag,
            share_mode: 2, external_pager: false, object: 0, offset: 0 }
    }

    fn same_attributes(&self, next: &Self) -> bool {
        self.protection == next.protection && self.max_protection == next.max_protection
            && self.inheritance == next.inheritance && self.user_tag == next.user_tag
            && self.share_mode == next.share_mode && self.external_pager == next.external_pager
    }
}

/// The task's VM map, including holes. Splits retain object offsets; compatible neighbours coalesce.
#[derive(Default)]
pub struct Regions {
    entries: BTreeMap<u64, Region>,
    references: HashMap<u128, (u32, Arc<ObjectState>)>,
    next_object: u64,
}

impl Regions {
    /// The containing entry, or the first entry above an unmapped address (vm_region's lookup semantics).
    pub fn query(&self, address: u64) -> Option<(u64, Region)> {
        if let Some((&start, &region)) = self.entries.range(..=address).next_back() {
            if address < region.end { return Some((start, region)); }
        }
        self.entries.range(address..).next().map(|(&start, &region)| (start, region))
    }

    pub fn references(&self, object: u128) -> u32 {
        self.references.get(&object).map_or(0, |(_, state)| state.references.load(Ordering::Acquire))
    }

    pub fn share_mode(&self, region: &Region) -> u8 {
        if region.share_mode != 2 || self.references(region.object) <= 1 { return region.share_mode; }
        if self.references[&region.object].1.shared.load(Ordering::Acquire) { 5 } else { 6 }
    }

    pub fn name_object(&self, object: u128, shared: bool) -> ObjectName {
        let state = self.references.get(&object).map(|(_, state)| state.clone()).unwrap_or_default();
        if shared { state.shared.store(true, Ordering::Relaxed); }
        state.references.fetch_add(1, Ordering::Release);
        ObjectName { object, state }
    }

    pub fn import_object(&mut self, name: &ObjectName) {
        self.references.entry(name.object).or_insert_with(|| (0, name.state.clone()));
    }

    fn add_reference(&mut self, object: u128) {
        let (local, state) = self.references.entry(object).or_default();
        *local += 1;
        state.references.fetch_add(1, Ordering::Release);
    }

    fn remove(&mut self, address: u64) -> Region {
        let region = self.entries.remove(&address).unwrap();
        let (local, state) = self.references.get_mut(&region.object).unwrap();
        *local -= 1;
        state.references.fetch_sub(1, Ordering::Release);
        if *local == 0 { self.references.remove(&region.object); }
        region
    }

    pub fn covers(&self, start: u64, size: u64) -> bool {
        let Some(end) = start.checked_add(size) else { return false; };
        let mut cursor = start;
        while cursor < end {
            let Some((base, region)) = self.query(cursor) else { return false; };
            if base > cursor { return false; }
            cursor = region.end;
        }
        true
    }

    fn split(&mut self, address: u64) {
        let Some((&base, &region)) = self.entries.range(..address).next_back() else { return; };
        if address >= region.end { return; }
        self.entries.get_mut(&base).unwrap().end = address;
        self.entries.insert(address, Region { offset: region.offset + address - base, ..region });
        self.add_reference(region.object);
    }

    pub fn unmap(&mut self, start: u64, size: u64) {
        if size == 0 { return; }
        let end = start + size;
        self.split(start);
        self.split(end);
        while let Some((&at, _)) = self.entries.range(start..end).next() { self.remove(at); }
    }

    pub fn map(&mut self, start: u64, size: u64, mut region: Region) {
        if size == 0 { return; }
        self.unmap(start, size);
        if region.object == 0 {
            self.next_object += 1;
            region.object = (1u128 << 127) | self.next_object as u128;
        }
        region.end = start + size;
        self.add_reference(region.object);
        self.entries.insert(start, region);
        self.coalesce(start);
    }

    /// every entry, in address order (dyld launch snapshots save them)
    pub fn entries(&self) -> Vec<(u64, Region)> {
        self.entries.iter().map(|(&start, &region)| (start, region)).collect()
    }

    /// a new anonymous object of this task's namespace (what map gives an object-less region)
    pub fn fresh_object(&mut self) -> u128 {
        self.next_object += 1;
        (1u128 << 127) | self.next_object as u128
    }

    fn joins(&self, start: u64, left: &Region, right: &Region) -> bool {
        left.same_attributes(right) && if left.object == right.object {
            left.offset + left.end - start == right.offset
        } else {
            !left.external_pager && !right.external_pager && left.share_mode == 2
                && left.object >> 127 != 0 && right.object >> 127 != 0
                && self.references(left.object) == 1 && self.references(right.object) == 1
        }
    }

    fn coalesce(&mut self, mut start: u64) {
        if let Some((&before, &previous)) = self.entries.range(..start).next_back() {
            if previous.end == start && self.joins(before, &previous, &self.entries[&start]) {
                let end = self.remove(start).end;
                self.entries.get_mut(&before).unwrap().end = end;
                start = before;
            }
        }
        loop {
            let region = self.entries[&start];
            let Some(&next) = self.entries.get(&region.end) else { break; };
            if !self.joins(start, &region, &next) { break; }
            self.remove(region.end);
            self.entries.get_mut(&start).unwrap().end = next.end;
        }
    }

    pub fn update(&mut self, start: u64, size: u64, mut change: impl FnMut(&mut Region)) -> bool {
        if size == 0 { return true; }
        if !self.covers(start, size) { return false; }
        let end = start + size;
        self.split(start);
        self.split(end);
        for (_, region) in self.entries.range_mut(start..end) { change(region); }
        let mut cursor = start;
        while let Some((&at, &region)) = self.entries.range(cursor..end).next() {
            cursor = region.end;
            self.coalesce(at);
        }
        true
    }

    pub fn protect(&mut self, start: u64, size: u64, protection: u32, maximum: bool) -> u64 {
        if !self.covers(start, size) { return 1; }
        if !maximum && protection & 0x10 == 0 {
            let mut cursor = start;
            while cursor < start + size {
                let (_, region) = self.query(cursor).unwrap();
                if protection & 7 & !region.max_protection != 0 { return 2; }
                cursor = region.end;
            }
        }
        self.update(start, size, |region| {
            if maximum { region.max_protection = protection & 7; region.protection &= protection & 7; }
            else { region.protection = protection & 7; }
        });
        0
    }
}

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

impl Drop for Regions {
    fn drop(&mut self) {
        for (local, state) in self.references.values() {
            state.references.fetch_sub(*local, Ordering::Release);
        }
    }
}

pub struct Arena {
    /// where the next reserve starts looking (a dyld launch snapshot saves and restores it)
    pub next: u64,
    pub regions: Regions,
}
impl Arena {
    pub fn new() -> Self {
        static NEXT_NAMESPACE: AtomicU64 = AtomicU64::new(1);
        let mut regions = Regions::default();
        regions.next_object = NEXT_NAMESPACE.fetch_add(1, Ordering::Relaxed) << 32;
        Arena { next: ARENA_LO, regions }
    }
    /// fresh, zeroed, page-aligned guest memory (never reused)
    pub fn alloc(&mut self, mem: Mem, size: u64) -> u64 {
        let size = page_up(size.max(1));
        let a = self.reserve(size, PAGE - 1);
        mem.zero_map(a, size);
        self.regions.map(a, size, Region::anonymous(0));
        a
    }

    /// A mapping syscall registers the range only after its host mapping succeeds.
    pub fn reserve(&mut self, size: u64, mask: u64) -> u64 {
        let size = page_up(size.max(1));
        let mask = mask | (PAGE - 1);
        let mut a = (self.next + mask) & !mask;
        while let Some((start, region)) = self.regions.query(a) {
            if start >= a + size { break; }
            a = (region.end + mask) & !mask;
        }
        assert!(a + size <= ARENA_HI, "guest arena exhausted");
        self.next = a + size + PAGE;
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
