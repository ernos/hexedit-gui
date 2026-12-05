//! Search: `memchr`'s SIMD scanners, chunked and parallelised, cancellable.
//!
//! Design notes that matter for the "instant search" goal:
//!
//! * **Prescan first.** Most searches hit within a screen or two of the cursor. A
//!   sequential prescan over the first few MB answers those in well under a
//!   millisecond, long before a 64-way parallel scan of the whole file could report.
//! * **Then fan out.** The remainder is scanned in fixed chunks, one per rayon task.
//!   Throughput scales with cores, which is what makes a full-file "not found"
//!   answer take tens of milliseconds instead of seconds.
//! * **Cancellable.** Every chunk checks one relaxed atomic load. Typing the next
//!   character in the search box therefore costs at most one chunk of wasted work,
//!   not a torn-down thread.
//! * **Overlap at chunk boundaries.** Each chunk scans `needle.len() - 1` bytes past
//!   its end but only counts matches that *start* inside it, so a match straddling a
//!   chunk edge is found exactly once.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use memchr::memmem;
use rayon::prelude::*;

use crate::buffer::ByteSource;

/// How many bytes to scan sequentially before fanning out.
const DEFAULT_PRESCAN: usize = 4 << 20;
/// Per-task chunk for the parallel phase. 8 MiB keeps task setup negligible and
/// still gives 64 chunks for a 512 MiB file (i.e. many more than the core count).
const DEFAULT_CHUNK: usize = 8 << 20;

/// All matches for one query, with the bookkeeping the UI needs.
pub struct FindAll {
    pub hits: Vec<u64>,
    /// Total matches found (may exceed `hits.len()` if `truncated`).
    pub count: u64,
    /// True when the hit cap was reached and collection stopped.
    pub truncated: bool,
    pub bytes_scanned: u64,
    pub elapsed_ns: u128,
    /// Whether cancellation interrupted this operation. Partial results are not final.
    pub cancelled: bool,
}

impl FindAll {
    pub fn bytes_per_second(&self) -> f64 {
        if self.elapsed_ns == 0 {
            return 0.0;
        }
        self.bytes_scanned as f64 / (self.elapsed_ns as f64 / 1e9)
    }
}

pub struct SearchEngine {
    pub threads: usize,
    pub chunk: usize,
    pub prescan: usize,
}

impl Default for SearchEngine {
    fn default() -> Self {
        Self {
            threads: rayon::current_num_threads(),
            chunk: DEFAULT_CHUNK,
            prescan: DEFAULT_PRESCAN,
        }
    }
}

impl SearchEngine {
    /// Find the first match at or after `from`.
    ///
    /// Returns the absolute offset of the earliest match in the file, not merely
    /// the first one any thread happened to see.
    pub fn find_first_slice(
        &self,
        hay: &[u8],
        needle: &[u8],
        from: usize,
        cancel: &AtomicBool,
    ) -> Option<u64> {
        if needle.is_empty() || from >= hay.len() || cancel.load(Ordering::Relaxed) {
            return None;
        }
        let hay = &hay[from..];

        // Phase 1: the common case — a hit within the first few MB.
        let prescan = self.prescan.min(hay.len());
        // Include enough lookahead that a candidate beginning inside the prescan
        // window but ending just beyond it is still visible. Only accept starts
        // whose first byte lies inside the intended window.
        let prescan_scan_end = (prescan + needle.len().saturating_sub(1)).min(hay.len());
        if let Some(p) = memmem::find(&hay[..prescan_scan_end], needle) {
            if p < prescan {
                return Some((from + p) as u64);
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }

        // Phase 2: every remaining chunk in parallel, then take the lowest chunk
        // that has a hit. Deterministic, complete, and no cancellation hazards.
        let chunk = self.chunk.max(needle.len()).max(1);
        // Scan disjoint start ranges with needle-length overlap. A match belongs
        // to the chunk containing its first byte, even when its tail crosses the
        // boundary. This preserves first-hit ordering and finds every boundary hit.
        let n_chunks = hay.len().div_ceil(chunk);
        let per_chunk: Vec<Option<usize>> = (0..n_chunks)
            .into_par_iter()
            .map(|i| {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let start = i * chunk;
                let end = ((i + 1) * chunk).min(hay.len());
                let scan_end = (end + needle.len().saturating_sub(1)).min(hay.len());
                memmem::find(&hay[start..scan_end], needle)
                    .filter(|p| start + *p < end)
                    .map(|p| start + p)
            })
            .collect();

        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        per_chunk
            .into_iter()
            .flatten()
            .min()
            .map(|p| (from + p) as u64)
    }

    /// Count every non-overlapping match in `hay` (the `grep -o` convention: a
    /// self-overlapping pattern like "aa" in "aaa" counts once).
    pub fn count_slice(&self, hay: &[u8], needle: &[u8], cancel: &AtomicBool) -> u64 {
        if needle.is_empty() || hay.is_empty() || cancel.load(Ordering::Relaxed) {
            return 0;
        }
        // Chunk-local `find_iter` cannot preserve greedy non-overlap semantics
        // because a match accepted at the end of one chunk can overlap the next
        // chunk's first match. Count sequentially with SIMD `find` and carry the
        // accepted match's end offset across each search. This is still a native
        // vectorized scan, and the UI runs it on a worker; cancellation is checked
        // before each potentially-large scan step.
        let mut count = 0u64;
        let mut pos = 0usize;
        while pos + needle.len() <= hay.len() {
            if cancel.load(Ordering::Relaxed) {
                return 0;
            }
            match memmem::find(&hay[pos..], needle) {
                Some(found) => {
                    pos += found + needle.len();
                    count += 1;
                }
                None => break,
            }
        }
        if cancel.load(Ordering::Relaxed) {
            0
        } else {
            count
        }
    }

    /// Collect all (including overlapping) matches with a cap, for the results pane.
    /// Results are sorted by file offset. This operation runs on a worker thread;
    /// cancellation clears partial data and is reported in `FindAll::cancelled`.
    pub fn find_all_slice(
        &self,
        hay: &[u8],
        needle: &[u8],
        from: usize,
        limit: usize,
        cancel: &AtomicBool,
    ) -> FindAll {
        let start_time = Instant::now();
        let mut hits = Vec::with_capacity(limit.min(4096));
        let mut truncated = false;

        if needle.is_empty() || from >= hay.len() || limit == 0 || cancel.load(Ordering::Relaxed) {
            return FindAll {
                hits,
                count: 0,
                truncated: false,
                bytes_scanned: 0,
                elapsed_ns: start_time.elapsed().as_nanos(),
                cancelled: cancel.load(Ordering::Relaxed),
            };
        }

        let hay = &hay[from..];
        let plen = needle.len().max(1);
        let chunk = self.chunk.max(plen).max(1);
        let n = hay.len();
        let n_chunks = n.div_ceil(chunk);

        // Chunks are scanned in parallel but results must be reported in file order,
        // so each chunk returns its own (small) hit list and we concatenate.
        let per_chunk: Vec<Vec<u64>> = (0..n_chunks)
            .into_par_iter()
            .map(|i| {
                let mut local = Vec::new();
                if cancel.load(Ordering::Relaxed) {
                    return local;
                }
                let start = i * chunk;
                let end = ((i + 1) * chunk).min(n);
                let scan_end = (end + plen - 1).min(n);
                let mut search_from = start;
                while search_from < scan_end {
                    match memmem::find(&hay[search_from..scan_end], needle) {
                        Some(rel) => {
                            let found = search_from + rel;
                            if found >= end {
                                break;
                            }
                            local.push((from + found) as u64);
                            search_from = found + 1; // allow overlapping matches
                        }
                        None => break,
                    }
                }
                local
            })
            .collect();

        let mut count = 0u64;
        for local in per_chunk {
            count += local.len() as u64;
            for h in local {
                if hits.len() < limit {
                    hits.push(h);
                } else {
                    truncated = true;
                }
            }
        }

        let cancelled = cancel.load(Ordering::Relaxed);
        FindAll {
            hits: if cancelled { Vec::new() } else { hits },
            count: if cancelled { 0 } else { count },
            truncated: !cancelled && truncated,
            bytes_scanned: if cancelled { 0 } else { n as u64 },
            elapsed_ns: start_time.elapsed().as_nanos(),
            cancelled,
        }
    }

    /// Search any [`ByteSource`] without requiring a memory map: reads `chunk`-sized
    /// blocks, carrying `needle.len()-1` bytes across the boundary. This is the path
    /// used on write-mode buffers and block devices.
    pub fn find_first_source(
        &self,
        src: &dyn ByteSource,
        needle: &[u8],
        from: u64,
        cancel: &AtomicBool,
    ) -> io::Result<Option<u64>> {
        if needle.is_empty() || from >= src.len() {
            return Ok(None);
        }
        let plen = needle.len();
        let carry_max = plen - 1;
        let chunk = self.chunk.max(plen);
        let mut buf = vec![0u8; chunk + carry_max];
        let mut carry = 0usize;
        let mut off = from;

        while off < src.len() {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let want = chunk.min((src.len() - off) as usize);
            let n = src.read_at(off, &mut buf[carry..carry + want])?;
            if n == 0 {
                break;
            }
            let scan_len = carry + n;
            if let Some(p) = memmem::find(&buf[..scan_len], needle) {
                let abs = off - carry as u64 + p as u64;
                // A match wholly inside the carry was already reported or is behind us.
                if abs >= from {
                    return Ok(Some(abs));
                }
            }
            // Keep the tail so the next chunk can complete a straddling match.
            let keep = carry_max.min(scan_len);
            buf.copy_within(scan_len - keep..scan_len, 0);
            carry = keep;
            off += n as u64;
        }
        Ok(None)
    }
}
