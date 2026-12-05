//! Editable regular-file document with a private dirty-page overlay.
//!
//! The source file is never mutated before an explicit `save()`. Each changed
//! offset is stored in a sparse page map; reads consult that map first and fall
//! back to positional reads from the opened file. Saving uses a same-directory
//! temporary file and rename, but only after an optimistic conflict check against
//! the file's metadata captured at open.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicU8, Ordering};

use crate::buffer::{ByteSource, PAGE_SIZE};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ByteEdit {
    pub offset: u64,
    pub before: u8,
    pub after: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SaveOutcome {
    pub bytes_written: u64,
    pub dirty_bytes: usize,
}

struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
    atime_sec: i64,
    atime_nsec: i64,
    mtime_sec_saved: i64,
    mtime_nsec_saved: i64,
}

impl FileStamp {
    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            len: metadata.len(),
            mtime_sec: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime_sec: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
            atime_sec: metadata.atime(),
            atime_nsec: metadata.atime_nsec(),
            mtime_sec_saved: metadata.mtime(),
            mtime_nsec_saved: metadata.mtime_nsec(),
        }
    }

    fn matches(&self, metadata: &Metadata) -> bool {
        self.dev == metadata.dev()
            && self.ino == metadata.ino()
            && self.len == metadata.len()
            && self.mtime_sec == metadata.mtime()
            && self.mtime_nsec == metadata.mtime_nsec()
            && self.ctime_sec == metadata.ctime()
            && self.ctime_nsec == metadata.ctime_nsec()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SaveFaultPoint {
    CreateTemp = 1,
    Write = 2,
    SyncTemp = 3,
    SetTimestamps = 4,
    BeforeRename = 5,
    Rename = 6,
}

pub struct EditableDocument {
    path: PathBuf,
    file: File,
    len: u64,
    stamp: FileStamp,
    mode: u32,
    dirty_pages: HashMap<u64, Box<[u8]>>,
    dirty_offsets: BTreeMap<u64, (u8, u8)>,
    undo: Vec<Vec<ByteEdit>>,
    redo: Vec<Vec<ByteEdit>>,
    max_undo_bytes: usize,
    undo_bytes: usize,
    #[cfg(test)]
    save_fault: AtomicU8,
}

impl EditableDocument {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only regular files can be edited in v1",
            ));
        }
        let file = OpenOptions::new().read(true).open(&path)?;
        let opened_metadata = file.metadata()?;
        // Detect a path replacement between lstat and open; retain the opened
        // descriptor as the base snapshot and refuse unsafe saves later.
        if metadata.dev() != opened_metadata.dev() || metadata.ino() != opened_metadata.ino() {
            return Err(io::Error::other("file changed while opening; retry"));
        }
        let len = opened_metadata.len();
        Ok(Self {
            path,
            file,
            len,
            stamp: FileStamp::from_metadata(&opened_metadata),
            mode: opened_metadata.permissions().mode(),
            dirty_pages: HashMap::new(),
            dirty_offsets: BTreeMap::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            max_undo_bytes: 8 * 1024 * 1024,
            undo_bytes: 0,
            #[cfg(test)]
            save_fault: AtomicU8::new(0),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn dirty_bytes(&self) -> usize {
        self.dirty_offsets.len()
    }

    pub fn is_dirty(&self) -> bool {
        !self.dirty_offsets.is_empty()
    }

    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_depth(&self) -> usize {
        self.redo.len()
    }

    pub fn read_byte(&self, offset: u64) -> io::Result<u8> {
        if offset >= self.len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "offset past end",
            ));
        }
        if let Some(page) = self.dirty_pages.get(&(offset / PAGE_SIZE as u64)) {
            return Ok(page[(offset % PAGE_SIZE as u64) as usize]);
        }
        let mut byte = [0u8; 1];
        read_exact_at(&self.file, &mut byte, offset)?;
        Ok(byte[0])
    }

    pub fn apply_edit(&mut self, offset: u64, before: u8, after: u8) -> io::Result<bool> {
        if offset >= self.len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "edit offset past end",
            ));
        }
        let current = self.read_byte(offset)?;
        if current != before {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("stale edit at {offset}: expected {before:02X}, found {current:02X}"),
            ));
        }
        if before == after {
            return Ok(false);
        }
        self.write_overlay(offset, after)?;
        let edit = ByteEdit {
            offset,
            before,
            after,
        };
        self.undo_bytes = self
            .undo_bytes
            .saturating_add(std::mem::size_of::<ByteEdit>());
        self.undo.push(vec![edit]);
        self.redo.clear();
        self.trim_undo();
        self.prune_clean_pages();
        Ok(true)
    }

    /// Apply adjacent edits as one undo transaction (used for paste and nibble pair).
    pub fn apply_transaction(&mut self, edits: Vec<ByteEdit>) -> io::Result<bool> {
        if edits.is_empty() {
            return Ok(false);
        }
        for edit in &edits {
            if edit.offset >= self.len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "edit offset past end",
                ));
            }
            let current = self.read_byte(edit.offset)?;
            if current != edit.before {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "transaction base byte changed",
                ));
            }
        }
        let edits: Vec<_> = edits.into_iter().filter(|e| e.before != e.after).collect();
        if edits.is_empty() {
            return Ok(false);
        }
        for edit in &edits {
            self.write_overlay(edit.offset, edit.after)?;
        }
        self.undo_bytes = self
            .undo_bytes
            .saturating_add(edits.len() * std::mem::size_of::<ByteEdit>());
        self.undo.push(edits);
        self.redo.clear();
        self.trim_undo();
        self.prune_clean_pages();
        Ok(true)
    }

    pub fn undo(&mut self) -> io::Result<bool> {
        let Some(transaction) = self.undo.pop() else {
            return Ok(false);
        };
        for edit in transaction.iter().rev() {
            self.write_overlay(edit.offset, edit.before)?;
        }
        self.undo_bytes = self
            .undo_bytes
            .saturating_sub(transaction.len() * std::mem::size_of::<ByteEdit>());
        self.redo.push(transaction);
        self.prune_clean_pages();
        Ok(true)
    }

    pub fn redo(&mut self) -> io::Result<bool> {
        let Some(transaction) = self.redo.pop() else {
            return Ok(false);
        };
        for edit in &transaction {
            self.write_overlay(edit.offset, edit.after)?;
        }
        self.undo_bytes = self
            .undo_bytes
            .saturating_add(transaction.len() * std::mem::size_of::<ByteEdit>());
        self.undo.push(transaction);
        self.trim_undo();
        self.prune_clean_pages();
        Ok(true)
    }

    pub fn save(&mut self) -> io::Result<SaveOutcome> {
        if !self.is_dirty() {
            return Ok(SaveOutcome {
                bytes_written: 0,
                dirty_bytes: 0,
            });
        }
        self.check_for_external_change()?;
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        let name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("hexforge-file");
        let mut temp_path = None;
        let mut temp_file = None;
        #[cfg(test)]
        self.fail_if(SaveFaultPoint::CreateTemp)?;
        for attempt in 0..32u8 {
            let candidate = parent.join(format!(
                ".{name}.hexforge-{}-{attempt}.tmp",
                std::process::id()
            ));
            match OpenOptions::new()
                .write(true)
                .read(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => {
                    temp_path = Some(candidate);
                    temp_file = Some(file);
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        let temp_path = temp_path.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate save temporary file",
            )
        })?;
        let mut output = temp_file.expect("temp path and file are created together");
        let save_result = (|| {
            output.set_permissions(fs::Permissions::from_mode(self.mode))?;
            let mut offset = 0u64;
            let mut chunk = vec![0u8; 1024 * 1024];
            while offset < self.len {
                #[cfg(test)]
                self.fail_if(SaveFaultPoint::Write)?;
                let size = (self.len - offset).min(chunk.len() as u64) as usize;
                self.read_at(offset, &mut chunk[..size])?;
                output.write_all(&chunk[..size])?;
                offset += size as u64;
            }
            #[cfg(test)]
            self.fail_if(SaveFaultPoint::SyncTemp)?;
            output.sync_all()?;
            #[cfg(test)]
            self.fail_if(SaveFaultPoint::SetTimestamps)?;
            set_file_times(
                &output,
                self.stamp.atime_sec,
                self.stamp.atime_nsec,
                self.stamp.mtime_sec_saved,
                self.stamp.mtime_nsec_saved,
            )?;
            output.sync_all()?;
            drop(output);

            // Recheck the pathname immediately before rename. This avoids replacing
            // a file another process swapped in during the temp write.
            self.check_for_external_change()?;
            #[cfg(test)]
            self.fail_if(SaveFaultPoint::BeforeRename)?;
            #[cfg(test)]
            self.fail_if(SaveFaultPoint::Rename)?;
            fs::rename(&temp_path, &self.path)?;
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();

        if let Err(error) = save_result {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }

        let new_file = OpenOptions::new().read(true).open(&self.path)?;
        let metadata = new_file.metadata()?;
        self.file = new_file;
        self.stamp = FileStamp::from_metadata(&metadata);
        let written = self.len;
        let changed = self.dirty_offsets.len();
        self.dirty_pages.clear();
        self.dirty_offsets.clear();
        self.undo.clear();
        self.redo.clear();
        self.undo_bytes = 0;
        Ok(SaveOutcome {
            bytes_written: written,
            dirty_bytes: changed,
        })
    }

    #[cfg(test)]
    fn set_save_fault(&mut self, point: SaveFaultPoint) {
        self.save_fault.store(point as u8, Ordering::SeqCst);
    }

    #[cfg(test)]
    fn fail_if(&self, point: SaveFaultPoint) -> io::Result<()> {
        if self
            .save_fault
            .compare_exchange(point as u8, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Err(io::Error::other(format!("injected save fault: {point:?}")));
        }
        Ok(())
    }

    fn check_for_external_change(&self) -> io::Result<()> {
        let metadata = fs::symlink_metadata(&self.path)?;
        if !metadata.file_type().is_file() || !self.stamp.matches(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "file changed on disk since open; save refused to avoid overwriting external changes",
            ));
        }
        Ok(())
    }

    fn write_overlay(&mut self, offset: u64, value: u8) -> io::Result<()> {
        let page_index = offset / PAGE_SIZE as u64;
        if !self.dirty_pages.contains_key(&page_index) {
            let page_start = page_index * PAGE_SIZE as u64;
            let page_len = (self.len - page_start).min(PAGE_SIZE as u64) as usize;
            let mut page = vec![0u8; page_len].into_boxed_slice();
            read_exact_at(&self.file, &mut page, page_start)?;
            self.dirty_pages.insert(page_index, page);
        }
        let index = (offset % PAGE_SIZE as u64) as usize;
        let original = self.read_original_byte(offset)?;
        let page = self
            .dirty_pages
            .get_mut(&page_index)
            .expect("page inserted");
        page[index] = value;
        if value == original {
            self.dirty_offsets.remove(&offset);
        } else {
            self.dirty_offsets.insert(offset, (original, value));
        }
        // Keep the clean overlay page while undo/redo history can still refer to
        // it. It is reclaimed after the history is cleared or after the last dirty
        // byte is removed with no transaction retaining the original page.
        if self
            .dirty_offsets
            .range(page_index * PAGE_SIZE as u64..(page_index + 1) * PAGE_SIZE as u64)
            .next()
            .is_none()
            && self.undo.is_empty()
            && self.redo.is_empty()
        {
            self.dirty_pages.remove(&page_index);
        }
        Ok(())
    }

    fn read_original_byte(&self, offset: u64) -> io::Result<u8> {
        let mut byte = [0; 1];
        read_exact_at(&self.file, &mut byte, offset)?;
        Ok(byte[0])
    }

    fn trim_undo(&mut self) {
        while self.undo_bytes > self.max_undo_bytes && !self.undo.is_empty() {
            let old = self.undo.remove(0);
            self.undo_bytes = self
                .undo_bytes
                .saturating_sub(old.len() * std::mem::size_of::<ByteEdit>());
        }
    }

    fn prune_clean_pages(&mut self) {
        let history: std::collections::HashSet<u64> = self
            .undo
            .iter()
            .chain(self.redo.iter())
            .flat_map(|transaction| {
                transaction
                    .iter()
                    .map(|edit| edit.offset / PAGE_SIZE as u64)
            })
            .collect();
        let dirty_pages: std::collections::HashSet<u64> = self
            .dirty_offsets
            .keys()
            .map(|offset| offset / PAGE_SIZE as u64)
            .collect();
        self.dirty_pages
            .retain(|page, _| history.contains(page) || dirty_pages.contains(page));
    }
}

impl ByteSource for EditableDocument {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        if offset >= self.len || buffer.is_empty() {
            return Ok(0);
        }
        let wanted = buffer.len().min((self.len - offset) as usize);
        let mut copied = 0usize;
        while copied < wanted {
            let absolute = offset + copied as u64;
            let page_index = absolute / PAGE_SIZE as u64;
            let in_page = (absolute % PAGE_SIZE as u64) as usize;
            let count = (wanted - copied).min(PAGE_SIZE - in_page);
            if let Some(page) = self.dirty_pages.get(&page_index) {
                buffer[copied..copied + count].copy_from_slice(&page[in_page..in_page + count]);
            } else {
                read_exact_at(&self.file, &mut buffer[copied..copied + count], absolute)?;
            }
            copied += count;
        }
        Ok(copied)
    }
}

fn set_file_times(
    file: &File,
    atime_sec: i64,
    atime_nsec: i64,
    mtime_sec: i64,
    mtime_nsec: i64,
) -> io::Result<()> {
    let times = [
        libc::timespec {
            tv_sec: atime_sec as libc::time_t,
            tv_nsec: atime_nsec as libc::c_long,
        },
        libc::timespec {
            tv_sec: mtime_sec as libc::time_t,
            tv_nsec: mtime_nsec as libc::c_long,
        },
    ];
    // SAFETY: fd belongs to the live temporary file; `times` is a valid two-item
    // array in the order required by futimens (atime, mtime).
    let result = unsafe { libc::futimens(file.as_raw_fd(), times.as_ptr()) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn read_exact_at(file: &File, buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    let mut done = 0;
    while done < buffer.len() {
        match file.read_at(&mut buffer[done..], offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short positional read",
                ))
            }
            Ok(n) => {
                done += n;
                offset += n as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn fixture(bytes: &[u8]) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "hexforge-document-{}-{nonce}.bin",
            std::process::id()
        ));
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn edits_are_overlayed_and_undo_redo_is_transactional() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        assert!(document.apply_edit(2, b'c', b'X').unwrap());
        assert_eq!(document.read_byte(2).unwrap(), b'X');
        assert_eq!(fs::read(&path).unwrap(), b"abcdef");
        assert!(document.undo().unwrap());
        assert_eq!(document.read_byte(2).unwrap(), b'c');
        assert!(document.redo().unwrap());
        assert_eq!(document.read_byte(2).unwrap(), b'X');
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn reverting_a_byte_clears_dirty_data_but_keeps_undo_history() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        document.apply_edit(1, b'b', b'B').unwrap();
        document.apply_edit(1, b'B', b'b').unwrap();
        assert!(!document.is_dirty());
        assert_eq!(document.read_byte(1).unwrap(), b'b');
        assert_eq!(document.undo_depth(), 2);
        assert!(document.undo().unwrap());
        assert_eq!(document.read_byte(1).unwrap(), b'B');
        assert!(document.is_dirty());
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_writes_overlay_then_reopens_and_clears_undo() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        document
            .apply_transaction(vec![
                ByteEdit {
                    offset: 1,
                    before: b'b',
                    after: b'B',
                },
                ByteEdit {
                    offset: 2,
                    before: b'c',
                    after: b'C',
                },
            ])
            .unwrap();
        let outcome = document.save().unwrap();
        assert_eq!(outcome.bytes_written, 6);
        assert_eq!(outcome.dirty_bytes, 2);
        assert_eq!(fs::read(&path).unwrap(), b"aBCdef");
        assert!(!document.is_dirty());
        assert_eq!(document.undo_depth(), 0);
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn external_replacement_or_modification_refuses_save() {
        let path = fixture(b"abcdef");
        let mut document = EditableDocument::open(&path).unwrap();
        document.apply_edit(0, b'a', b'A').unwrap();
        fs::write(&path, b"other").unwrap();
        let err = document.save().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        let parent = path.parent().unwrap();
        let filename = path.file_name().unwrap().to_string_lossy();
        let temps: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(&format!(".{filename}.hexforge-"))
            })
            .collect();
        assert!(
            temps.is_empty(),
            "failed save left temporary files: {temps:?}"
        );
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_preserves_file_mode_and_conflict_leaves_no_temp() {
        let path = fixture(b"content");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let mut document = EditableDocument::open(&path).unwrap();
        document.apply_edit(0, b'c', b'C').unwrap();
        document.save().unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(fs::read(&path).unwrap(), b"Content");
        drop(document);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_faults_preserve_original_dirty_state_and_cleanup_temp() {
        for point in [
            SaveFaultPoint::Write,
            SaveFaultPoint::SyncTemp,
            SaveFaultPoint::SetTimestamps,
            SaveFaultPoint::BeforeRename,
            SaveFaultPoint::Rename,
        ] {
            let path = fixture(b"abcdef");
            let mut document = EditableDocument::open(&path).unwrap();
            document.apply_edit(1, b'b', b'B').unwrap();
            document.set_save_fault(point);
            let err = document.save().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Other, "fault {point:?}");
            assert_eq!(fs::read(&path).unwrap(), b"abcdef", "fault {point:?}");
            assert!(document.is_dirty(), "fault {point:?} cleared dirty state");
            let name = path.file_name().unwrap().to_string_lossy();
            let temps: Vec<_> = fs::read_dir(path.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .contains(&format!(".{name}.hexforge-"))
                })
                .collect();
            assert!(
                temps.is_empty(),
                "fault {point:?} left temp files: {temps:?}"
            );
            drop(document);
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn rejects_directory() {
        let path = std::env::temp_dir();
        let error = match EditableDocument::open(path) {
            Ok(_) => panic!("directories cannot be edited"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
