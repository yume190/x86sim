use memmap2::{Mmap, MmapOptions};
use same_file::Handle;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{fence, AtomicU64, Ordering};

const HEADER: usize = 4096;

#[derive(Default)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub seq: u64,
    // softbuffer uses 0x00RRGGBB, independently of host byte order.
    pub pixels: Vec<u32>,
}

pub struct Ring {
    map: Mmap,
    scratch: Vec<u32>,
    identity: Handle,
    slots: usize,
    slot_bytes: usize,
}

impl Ring {
    pub fn open(path: &Path) -> io::Result<Option<Self>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if file.metadata()?.len() < HEADER as u64 {
            return Ok(None);
        }
        // The producer owns the file and must not truncate it while mapped. Its protocol
        // writes each unused slot, then publishes sequence numbers with release stores.
        let map = unsafe { MmapOptions::new().map(&file)? };
        let identity = Handle::from_file(file)?;
        let mut ring = Self { map, scratch: Vec::new(), identity, slots: 0, slot_bytes: 0 };
        let magic = ring.word(0).to_le_bytes();
        if &magic != b"SFBR" {
            return Ok(None); // The producer may still be initializing the header.
        }
        let version = ring.word(4);
        if version != 1 && version != 2 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported SFBR version"));
        }
        let slots = ring.word(8) as usize;
        let bytes = ring.word(12) as usize;
        if slots < 2 || slots > (HEADER - 64) / 32 || bytes == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid SFBR slot layout"));
        }
        let size = slots.checked_mul(bytes).and_then(|n| HEADER.checked_add(n));
        if size.is_none_or(|n| n > ring.map.len()) {
            return Ok(None); // Wait for the producer to finish sizing its file.
        }
        ring.slots = slots;
        ring.slot_bytes = bytes;
        Ok(Some(ring))
    }

    pub fn refresh(&mut self, path: &Path) -> io::Result<bool> {
        let identity = match Handle::from_path(path) {
            Ok(identity) => identity,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        if identity != self.identity {
            if let Some(ring) = Self::open(path)? {
                *self = ring;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn word(&self, offset: usize) -> u32 {
        // All header fields and pixel rows in SFBR are 32-bit aligned. Volatile
        // loads observe the external writer rather than cached Rust references.
        u32::from_le(unsafe { self.map.as_ptr().add(offset).cast::<u32>().read_volatile() })
    }

    fn sequence(&self, offset: usize) -> u64 {
        // SFBR sequence fields are naturally aligned, shared atomic u64 values.
        u64::from_le(unsafe {
            (&*self.map.as_ptr().add(offset).cast::<AtomicU64>()).load(Ordering::Acquire)
        })
    }

    pub fn update(&mut self, frame: &mut Frame) -> io::Result<bool> {
        let seq = self.sequence(32);
        if seq == 0 || seq == frame.seq {
            return Ok(false);
        }
        let latest = self.word(40) as usize;
        let slots = self.slots;
        let bytes = self.slot_bytes;
        if latest >= slots {
            return Ok(false);
        }
        let offset = 64 + 32 * latest;
        let slot_seq = self.sequence(offset);
        if slot_seq == 0 || slot_seq != seq {
            return Ok(false);
        }
        let width = self.word(offset + 16);
        let height = self.word(offset + 20);
        let stride = self.word(offset + 24) as usize;
        let base = HEADER + latest * bytes;
        let row_bytes = (width as usize).checked_mul(4);
        let length = stride.checked_mul(height as usize);
        if width == 0 || height == 0 || stride % 4 != 0 || base % 4 != 0
            || row_bytes.is_none_or(|n| n > stride)
            || length.is_none_or(|n| n > bytes || n > self.map.len().saturating_sub(base))
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid SFBR frame dimensions"));
        }
        self.scratch.resize(width as usize * height as usize, 0);
        for y in 0..height as usize {
            for x in 0..width as usize {
                let pixel = self.word(base + y * stride + x * 4);
                self.scratch[y * width as usize + x] = pixel & 0x00ff_ffff;
            }
        }
        // Keep all pixel reads before the second sequence check. A lapped slot
        // invalidates the snapshot; leave the last displayed frame intact.
        fence(Ordering::SeqCst);
        if self.sequence(offset) != slot_seq {
            return Ok(false);
        }
        std::mem::swap(&mut frame.pixels, &mut self.scratch);
        frame.width = width;
        frame.height = height;
        frame.seq = slot_seq;
        Ok(true)
    }
}
