//! A single logical line.
//!
//! Lines opened from a file are byte ranges into one shared buffer: a
//! read-only memory map for a regular unencrypted file above the size floor,
//! or one heap buffer when the file was read or decrypted. Editing a line
//! replaces that range with its own `Rc<str>`. Copying a line (undo
//! bookkeeping that still holds a `Line`, yank of the handle, duplication)
//! clones the `Rc` and does not copy the text.

use std::fmt;
use std::rc::Rc;
use std::sync::OnceLock;

/// Where a line's bytes live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineBacking {
    /// A subslice of a read-only file mapping.
    Mmap,
    /// A subslice of one shared heap buffer (read fallback, decrypted
    /// plaintext, or `Buffer::from_text`).
    Shared,
    /// An individually allocated `Rc<str>`.
    Owned,
}

struct MappedFile {
    /// Canonical path when the platform could resolve one.
    path: std::path::PathBuf,
    /// Unix device and inode. Unused on other platforms, where `path` is the
    /// identity (`volume_serial_number` / `file_index` are still unstable).
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    /// Length at map time. A shorter length on the same file means the
    /// mapping is no longer safe to read (SIGBUS / a stale view).
    len: u64,
}

/// Shared file bytes. The map variant is only constructed for a successful
/// read-only mapping of a regular file.
pub(crate) struct FileBytes {
    inner: FileBytesInner,
    mapped: Option<MappedFile>,
}

enum FileBytesInner {
    Mapped(memmap2::Mmap),
    Owned(Vec<u8>),
}

impl FileBytes {
    pub(crate) fn mapped(
        map: memmap2::Mmap,
        path: &std::path::Path,
        meta: &std::fs::Metadata,
    ) -> Self {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        Self {
            inner: FileBytesInner::Mapped(map),
            mapped: Some(MappedFile {
                path,
                #[cfg(unix)]
                dev: {
                    use std::os::unix::fs::MetadataExt;
                    meta.dev()
                },
                #[cfg(unix)]
                ino: {
                    use std::os::unix::fs::MetadataExt;
                    meta.ino()
                },
                len: meta.len(),
            }),
        }
    }

    pub(crate) fn owned(data: Vec<u8>) -> Self {
        Self {
            inner: FileBytesInner::Owned(data),
            mapped: None,
        }
    }

    /// `path` is the file this mapping was taken from.
    pub(crate) fn same_file(&self, path: &std::path::Path) -> bool {
        let Some(mapped) = &self.mapped else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Ok(meta) = std::fs::metadata(path) else {
                return false;
            };
            meta.dev() == mapped.dev && meta.ino() == mapped.ino
        }
        #[cfg(not(unix))]
        {
            let here = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            here == mapped.path
        }
    }

    /// The mapped file was truncated below the length we mapped.
    ///
    /// A missing path is not truncation: on Unix the inode stays readable
    /// after unlink. On Unix a different inode at that path is a replacement,
    /// and this mapping still refers to the previous one.
    pub(crate) fn was_truncated(&self) -> bool {
        let Some(mapped) = &self.mapped else {
            return false;
        };
        if !self.is_mapped() {
            return false;
        }
        let Ok(meta) = std::fs::metadata(&mapped.path) else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.dev() != mapped.dev || meta.ino() != mapped.ino {
                return false;
            }
        }
        meta.len() < mapped.len
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        match &self.inner {
            FileBytesInner::Mapped(map) => map,
            FileBytesInner::Owned(data) => data,
        }
    }

    pub(crate) fn is_mapped(&self) -> bool {
        matches!(self.inner, FileBytesInner::Mapped(_))
    }

    pub(crate) fn len(&self) -> usize {
        self.as_bytes().len()
    }

    pub(crate) fn mapped_path(&self) -> Option<&std::path::Path> {
        self.mapped.as_ref().map(|mapped| mapped.path.as_path())
    }

    /// Hand the bytes to a caller that needs an owned buffer.
    ///
    /// A mapping is copied once here. The open path does not call this; it
    /// keeps the map and indexes it.
    pub(crate) fn into_vec(self) -> Vec<u8> {
        match self.inner {
            FileBytesInner::Owned(data) => data,
            FileBytesInner::Mapped(map) => map.to_vec(),
        }
    }
}

#[derive(Clone)]
enum LineStorage {
    /// A span of a private heap buffer. The bytes do not alias a live file.
    Shared {
        bytes: Rc<FileBytes>,
        start: usize,
        end: usize,
    },
    /// A span of a file mapping. `text` is a private UTF-8 snapshot filled on
    /// the first `as_str`, so the `&str` does not alias the mapping.
    Mapped {
        bytes: Rc<FileBytes>,
        start: usize,
        end: usize,
        text: OnceLock<Rc<str>>,
    },
    Owned(Rc<str>),
}

#[derive(Clone)]
pub struct Line {
    storage: LineStorage,
}

/// Copy `bytes[start..end]` and only then treat the copy as UTF-8.
///
/// The copy is plain bytes, so a concurrent rewrite of a mapping can tear
/// the snapshot but cannot make an `&str` point at the mapping. Invalid
/// bytes become the lossy replacement rather than a panic.
fn private_utf8(bytes: &[u8], start: usize, end: usize) -> Rc<str> {
    let raw = bytes
        .get(start..end)
        .map(|slice| slice.to_vec())
        .unwrap_or_default();
    match String::from_utf8(raw) {
        Ok(text) => Rc::from(text),
        Err(err) => Rc::from(String::from_utf8_lossy(err.as_bytes()).into_owned()),
    }
}

impl Line {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            storage: LineStorage::Owned(Rc::from(text.into().into_boxed_str())),
        }
    }

    pub fn empty() -> Self {
        Self::new(String::new())
    }

    /// A line whose text is `bytes[start..end]`, already known to be valid UTF-8
    /// when `bytes` is a private heap buffer.
    pub(crate) fn shared(bytes: Rc<FileBytes>, start: usize, end: usize) -> Self {
        debug_assert!(start <= end && end <= bytes.len());
        let storage = if bytes.is_mapped() {
            LineStorage::Mapped {
                bytes,
                start,
                end,
                text: OnceLock::new(),
            }
        } else {
            LineStorage::Shared { bytes, start, end }
        };
        Self { storage }
    }

    pub fn backing(&self) -> LineBacking {
        match &self.storage {
            LineStorage::Owned(_) => LineBacking::Owned,
            LineStorage::Mapped { .. } => LineBacking::Mmap,
            LineStorage::Shared { .. } => LineBacking::Shared,
        }
    }

    /// Length of the shared buffer this line indexes, when it has one.
    pub fn shared_byte_len(&self) -> Option<usize> {
        match &self.storage {
            LineStorage::Shared { bytes, .. } | LineStorage::Mapped { bytes, .. } => {
                Some(bytes.len())
            }
            LineStorage::Owned(_) => None,
        }
    }

    /// True when `as_str()` is a pointer into a private shared heap buffer.
    ///
    /// A file mapping never qualifies. Its `&str` is a private snapshot, so a
    /// same-length rewrite of the file cannot invalidate it.
    pub fn text_points_into_shared(&self) -> bool {
        let LineStorage::Shared { bytes, start, end } = &self.storage else {
            return false;
        };
        let shared = bytes.as_bytes();
        if *start > *end || *end > shared.len() {
            return false;
        }
        let slice = &shared[*start..*end];
        let text = self.as_str();
        std::ptr::eq(slice, text.as_bytes())
    }

    /// True when both lines reference the same allocation (one map, one heap
    /// buffer, or one `Rc<str>`).
    pub fn shares_allocation_with(&self, other: &Line) -> bool {
        match (&self.storage, &other.storage) {
            (LineStorage::Owned(left), LineStorage::Owned(right)) => Rc::ptr_eq(left, right),
            (
                LineStorage::Shared { bytes: left, .. } | LineStorage::Mapped { bytes: left, .. },
                LineStorage::Shared { bytes: right, .. } | LineStorage::Mapped { bytes: right, .. },
            ) => Rc::ptr_eq(left, right),
            _ => false,
        }
    }

    pub(crate) fn mapped_bytes(&self) -> Option<Rc<FileBytes>> {
        match &self.storage {
            LineStorage::Mapped { bytes, .. } => Some(Rc::clone(bytes)),
            _ => None,
        }
    }

    /// Replace a mapped span with its private snapshot so the line no longer
    /// reads the file. Heap-shared and owned lines are left alone.
    pub(crate) fn detach_from_map(&mut self) {
        let owned = match &self.storage {
            LineStorage::Mapped {
                bytes,
                start,
                end,
                text,
            } => text
                .get_or_init(|| private_utf8(bytes.as_bytes(), *start, *end))
                .clone(),
            _ => return,
        };
        self.storage = LineStorage::Owned(owned);
    }

    #[allow(unsafe_code)]
    pub fn as_str(&self) -> &str {
        match &self.storage {
            LineStorage::Owned(text) => text,
            LineStorage::Mapped {
                bytes,
                start,
                end,
                text,
            } => text.get_or_init(|| private_utf8(bytes.as_bytes(), *start, *end)),
            LineStorage::Shared { bytes, start, end } => {
                let slice = &bytes.as_bytes()[*start..*end];
                // SAFETY: this variant is only built for a heap `FileBytes`.
                // That buffer is private and immutable, `ensure_utf8` accepted
                // it before the spans were built, and the spans are split on
                // ASCII CR/LF or a 3-byte BOM, which are UTF-8 boundaries.
                // A file mapping uses `LineStorage::Mapped` and never reaches
                // this arm: its bytes can change under us.
                unsafe { std::str::from_utf8_unchecked(slice) }
            }
        }
    }

    pub fn len_bytes(&self) -> usize {
        self.as_str().len()
    }

    pub fn is_empty(&self) -> bool {
        self.as_str().is_empty()
    }

    pub fn char_count(&self) -> usize {
        self.as_str().chars().count()
    }

    /// Byte offset of the last character, or 0 for an empty line.
    pub fn last_char_byte(&self) -> usize {
        let text = self.as_str();
        if text.is_empty() {
            0
        } else {
            let mut idx = text.len();
            loop {
                idx -= 1;
                if text.is_char_boundary(idx) {
                    return idx;
                }
            }
        }
    }
}

impl Default for Line {
    fn default() -> Self {
        Self::empty()
    }
}

impl From<&str> for Line {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl PartialEq for Line {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Line {}

impl fmt::Debug for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Line")
            .field("text", &self.as_str())
            .field("backing", &self.backing())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cow_sharing() {
        let a = Line::new("hello");
        let b = a.clone();
        assert!(a.shares_allocation_with(&b));
        assert_eq!(a.backing(), LineBacking::Owned);
        assert!(!a.text_points_into_shared());
        assert_eq!(a.last_char_byte(), 4);
        assert_eq!(Line::empty().last_char_byte(), 0);
    }
}
