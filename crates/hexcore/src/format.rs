//! Fast, allocation-free row formatting for the GTK draw callback.
//!
//! Each byte is rendered as two hex digits plus a separator. In v1, the GUI can
//! either draw individual glyphs via one reusable Pango layout per row, or consume
//! `RowFormatter::format_into`'s stable ASCII string and apply byte-class colors as
//! Pango attribute runs. The returned structure tells the UI exactly where each
//! byte belongs without allocating per cell.

/// Semantic byte class used for syntax-like coloring in the hex and ASCII panes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ByteClass {
    Zero,
    Printable,
    Whitespace,
    Control,
    High,
}

/// Classify one byte for optional subtle highlighting.
#[inline]
pub fn classify(b: u8) -> ByteClass {
    match b {
        0 => ByteClass::Zero,
        b' ' | b'\t' | b'\n' | b'\r' => ByteClass::Whitespace,
        b'!'..=b'~' => ByteClass::Printable,
        0x01..=0x1f | 0x7f => ByteClass::Control,
        _ => ByteClass::High,
    }
}

/// Reusable formatter. Construct once when opening a file; call `format_into` once
/// per visible row as the viewport is redrawn.
pub struct RowFormatter {
    bytes_per_row: usize,
    hex: Vec<u8>,
    ascii: Vec<u8>,
    classes: Vec<ByteClass>,
}

impl RowFormatter {
    pub fn new(bytes_per_row: usize) -> Self {
        let n = bytes_per_row.max(1);
        Self {
            bytes_per_row: n,
            hex: vec![b' '; n * 3 - 1],
            ascii: vec![b' '; n],
            classes: vec![ByteClass::Control; n],
        }
    }

    pub fn bytes_per_row(&self) -> usize {
        self.bytes_per_row
    }

    /// Format bytes into reusable buffers.
    ///
    /// Returns `(hex_bytes, ascii_bytes, classes)`; each slice is valid only until
    /// the next call on this formatter. The hex layout is `XX XX XX`, no trailing
    /// spaces. At EOF, missing bytes are spaces, not zeroes.
    pub fn format_into(&mut self, data: &[u8]) -> (&[u8], &[u8], &[ByteClass]) {
        self.hex.fill(b' ');
        self.ascii.fill(b' ');
        let n = data.len().min(self.bytes_per_row);
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        for (i, &b) in data[..n].iter().enumerate() {
            let at = i * 3;
            self.hex[at] = HEX[(b >> 4) as usize];
            self.hex[at + 1] = HEX[(b & 0x0f) as usize];
            self.ascii[i] = if (0x20..=0x7e).contains(&b) { b } else { b'.' };
            self.classes[i] = classify(b);
        }
        (&self.hex, &self.ascii, &self.classes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_simple_row() {
        let mut f = RowFormatter::new(4);
        let (hex, ascii, classes) = f.format_into(&[0x41, 0x00, 0xff, 0x20]);
        assert_eq!(hex, b"41 00 FF 20");
        assert_eq!(ascii, b"A.. ");
        assert_eq!(
            classes,
            &[
                ByteClass::Printable,
                ByteClass::Zero,
                ByteClass::High,
                ByteClass::Whitespace
            ]
        );
    }

    #[test]
    fn eof_padding_is_spaces() {
        let mut f = RowFormatter::new(4);
        let (hex, ascii, _) = f.format_into(&[0x01]);
        assert_eq!(hex, b"01         ");
        assert_eq!(ascii, b".   ");
    }
}

#[cfg(test)]
mod search_tests {
    use crate::search::SearchEngine;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn chunk_boundary_counting() {
        let engine = SearchEngine {
            threads: 2,
            chunk: 4,
            prescan: 0,
        };
        let cancel = AtomicBool::new(false);
        assert_eq!(engine.count_slice(b"aaaabaa", b"ab", &cancel), 1);
    }

    #[test]
    fn match_across_chunk_boundary() {
        let engine = SearchEngine {
            threads: 2,
            chunk: 4,
            prescan: 0,
        };
        let cancel = AtomicBool::new(false);
        assert_eq!(engine.count_slice(b"0123ABCDEF", b"3A", &cancel), 1);
        assert_eq!(
            engine.find_first_slice(b"0123ABCDEF", b"3A", 0, &cancel),
            Some(3)
        );
    }

    #[test]
    fn first_match_crossing_prescan_boundary_is_found() {
        let engine = SearchEngine {
            threads: 2,
            chunk: 4,
            prescan: 4,
        };
        let cancel = AtomicBool::new(false);
        assert_eq!(
            engine.find_first_slice(b"0123ABCDEF", b"3A", 0, &cancel),
            Some(3)
        );
    }

    #[test]
    fn count_preserves_global_greedy_non_overlap() {
        let engine = SearchEngine {
            threads: 2,
            chunk: 2,
            prescan: 0,
        };
        let cancel = AtomicBool::new(false);
        assert_eq!(engine.count_slice(b"abbb", b"bb", &cancel), 1);
    }

    #[test]
    fn cancelled_first_search_returns_none() {
        let engine = SearchEngine::default();
        let cancel = AtomicBool::new(true);
        assert_eq!(
            engine.find_first_slice(b"find me", b"find", 0, &cancel),
            None
        );
    }

    #[test]
    fn find_all_reports_boundary_hits_and_cancellation() {
        let engine = SearchEngine {
            threads: 2,
            chunk: 4,
            prescan: 0,
        };
        let cancel = AtomicBool::new(false);
        let result = engine.find_all_slice(b"0123ABCDEF", b"3A", 0, 10, &cancel);
        assert_eq!(result.hits, vec![3]);
        assert_eq!(result.count, 1);
        assert!(!result.cancelled);

        let overlaps = engine.find_all_slice(b"aaa", b"aa", 0, 10, &cancel);
        assert_eq!(overlaps.hits, vec![0, 1]);
        assert_eq!(overlaps.count, 2);

        let cancelled = AtomicBool::new(true);
        let result = engine.find_all_slice(b"0123ABCDEF", b"3A", 0, 10, &cancelled);
        assert!(result.hits.is_empty());
        assert_eq!(result.count, 0);
        assert!(result.cancelled);
    }
}

// Keep `io` in this module's import namespace for API docs and to make it obvious
// that the GTK adapter must handle fallible reads (external truncation / I/O errors).
#[allow(unused_imports)]
use std::io;
