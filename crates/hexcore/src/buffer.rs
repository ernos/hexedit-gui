//! Byte sources: everything the GUI needs to turn an offset into bytes.
//!
//! Two implementations, because they answer different questions:
//!
//! * [`MmapSource`] — read-only, zero-copy. One `mmap` at open, then page faults do
//!   the paging. This is the fastest possible path for a read-mostly hex editor and
//!   it is what "scroll instantly through a 500 MB file" is built on.
//! * [`PreadCache`] — a fixed-size page cache over `pread`. Needed once we overwrite
//!   bytes (a private copy of dirtied pages), and it is the safe path for files that
//!   could shrink under us: a truncated file makes `mmap` raise SIGBUS, which no
//!   amount of `Result` handling can catch. Do not use `MmapSource` for write mode.
//!
//! Both expose the same [`ByteSource`] trait so search and the GUI can be written
//! once against either.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Page granularity for [`PreadCache`]. 64 KiB is 16 pages of 4 KiB: large enough
/// that a sequential scroll touches few syscalls, small enough that a cache miss
/// costs one `pread` of ordinary size.
pub const PAGE_SIZE: usize = 64 * 1024;

/// Random-access view of the bytes being edited.
pub trait ByteSource: Send + Sync {
    fn len(&self) -> u64;

    /// Copy up to `buf.len()` bytes starting at `offset`.
    ///
    /// Returns the number of bytes actually copied, which is short only at EOF.
    /// Callers must not assume a full read.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ---------------------------------------------------------------------------
// mmap source
// ---------------------------------------------------------------------------

/// Zero-copy read-only source backed by `memmap2`.
pub struct MmapSource {
    map: memmap2::Mmap,
}

impl MmapSource {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "refusing to mmap an empty file",
            ));
        }
        // SAFETY: read-only mapping. It is only sound while nothing truncates the
        // file. That is why write mode and the "file changed on disk" check must
        // use `PreadCache` / reopen instead of trusting this mapping.
        let map = unsafe { memmap2::Mmap::map(&file)? };
        Ok(Self { map })
    }

    /// Zero-copy access to the whole file. The GUI's hot path uses this directly;
    /// `read_at` exists only so the same code can also run over `PreadCache`.
    pub fn slice(&self) -> &[u8] {
        &self.map
    }
}

impl ByteSource for MmapSource {
    fn len(&self) -> u64 {
        self.map.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let bytes = self.map.as_ref();
        let start = offset as usize;
        if start >= bytes.len() {
            return Ok(0);
        }
        let n = buf.len().min(bytes.len() - start);
        buf[..n].copy_from_slice(&bytes[start..start + n]);
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// pread page cache
// ---------------------------------------------------------------------------

/// A slot is either a valid cached page (`tag` = page index) or free.
struct Slot {
    tag: u64,
    valid: bool,
    filled: usize,
    data: Box<[u8]>,
}

/// Direct-mapped page cache over `pread`.
///
/// Direct-mapped (slot = page % n_slots) rather than an LRU: it is a single
/// multiply-and-mask with no bookkeeping on the hit path, and the access patterns
/// that matter here (sequential scroll, page-down, goto) are stride-1, so conflict
/// misses basically never happen. Each slot has its own mutex, so a search thread
/// and the UI thread can be pulling different pages without serialising.
pub struct PreadCache {
    file: File,
    len: u64,
    slots: Box<[Mutex<Slot>]>,
    mask: usize,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl PreadCache {
    pub fn open(path: &Path, max_pages: usize) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Self::from_file(file, len, max_pages)
    }

    pub fn from_file(file: File, len: u64, max_pages: usize) -> io::Result<Self> {
        let n_slots = max_pages.max(1).next_power_of_two();
        let slots = (0..n_slots)
            .map(|_| {
                Mutex::new(Slot {
                    tag: u64::MAX,
                    valid: false,
                    filled: 0,
                    data: vec![0u8; PAGE_SIZE].into_boxed_slice(),
                })
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Ok(Self {
            file,
            len,
            slots,
            mask: n_slots - 1,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        })
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }
}

impl ByteSource for PreadCache {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut done = 0usize;
        while done < buf.len() {
            let off = offset + done as u64;
            if off >= self.len {
                break;
            }
            let page = off / PAGE_SIZE as u64;
            let in_page = (off % PAGE_SIZE as u64) as usize;
            let slot_idx = (page as usize) & self.mask;

            let mut slot = self.slots[slot_idx].lock().unwrap();
            if !slot.valid || slot.tag != page {
                let page_start = page * PAGE_SIZE as u64;
                let want = ((self.len - page_start) as usize).min(PAGE_SIZE);
                let n = self.file.read_at(&mut slot.data[..want], page_start)?;
                slot.filled = n;
                slot.tag = page;
                slot.valid = true;
                self.misses.fetch_add(1, Ordering::Relaxed);
            } else {
                self.hits.fetch_add(1, Ordering::Relaxed);
            }

            let avail = slot.filled.saturating_sub(in_page);
            if avail == 0 {
                break;
            }
            let n = avail.min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&slot.data[in_page..in_page + n]);
            done += n;
        }
        Ok(done)
    }
}
