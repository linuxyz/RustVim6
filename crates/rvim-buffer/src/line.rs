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

/// Identity of the file a mapping was taken from, so a later save can tell
/// whether it is about to overwrite that same inode.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    dev: u64,
    ino: u64,
}

impl FileIdentity {
    pub(crate) fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            Self {
                dev: u64::from(meta.volume_serial_number()),
                ino: meta.file_index().unwrap_or(0),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = meta;
            Self { dev: 0, ino: 0 }
        }
    }
}

struct MappedFile {
    path: std::path::PathBuf,
    identity: FileIdentity,
    /// Length at map time. A shorter length on the same inode means the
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
        Self {
            inner: FileBytesInner::Mapped(map),
            mapped: Some(MappedFile {
                path: path.to_path_buf(),
                identity: FileIdentity::of(meta),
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

    /// The path still names this mapping's inode.
    pub(crate) fn same_file(&self, path: &std::path::Path) -> bool {
        let Some(mapped) = &self.mapped else {
            return false;
        };
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        FileIdentity::of(&meta) == mapped.identity
    }

    /// The mapped inode was truncated below the length we mapped.
    ///
    /// A missing path is not truncation: on Unix the inode stays readable
    /// after unlink. A different inode is a replacement, and this mapping
    /// still refers to the previous one.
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
        FileIdentity::of(&meta) == mapped.identity && meta.len() < mapped.len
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
    Shared {
        bytes: Rc<FileBytes>,
        start: usize,
        end: usize,
    },
    Owned(Rc<str>),
}

#[derive(Clone)]
pub struct Line {
    storage: LineStorage,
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

    /// A line whose text is `bytes[start..end]`, already known to be valid UTF-8.
    pub(crate) fn shared(bytes: Rc<FileBytes>, start: usize, end: usize) -> Self {
        debug_assert!(start <= end && end <= bytes.len());
        Self {
            storage: LineStorage::Shared { bytes, start, end },
        }
    }

    pub fn backing(&self) -> LineBacking {
        match &self.storage {
            LineStorage::Owned(_) => LineBacking::Owned,
            LineStorage::Shared { bytes, .. } => {
                if bytes.is_mapped() {
                    LineBacking::Mmap
                } else {
                    LineBacking::Shared
                }
            }
        }
    }

    /// Length of the shared buffer this line indexes, when it has one.
    pub fn shared_byte_len(&self) -> Option<usize> {
        match &self.storage {
            LineStorage::Shared { bytes, .. } => Some(bytes.len()),
            LineStorage::Owned(_) => None,
        }
    }

    /// True when `as_str()` is a pointer into the shared buffer, not a copy.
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
            (LineStorage::Shared { bytes: left, .. }, LineStorage::Shared { bytes: right, .. }) => {
                Rc::ptr_eq(left, right)
            }
            _ => false,
        }
    }

    pub(crate) fn mapped_bytes(&self) -> Option<Rc<FileBytes>> {
        match &self.storage {
            LineStorage::Shared { bytes, .. } if bytes.is_mapped() => Some(Rc::clone(bytes)),
            _ => None,
        }
    }

    pub(crate) fn span_of(&self, bytes: &Rc<FileBytes>) -> Option<(usize, usize)> {
        match &self.storage {
            LineStorage::Shared {
                bytes: these,
                start,
                end,
            } if Rc::ptr_eq(these, bytes) => Some((*start, *end)),
            _ => None,
        }
    }

    pub(crate) fn file_was_truncated(&self) -> bool {
        match &self.storage {
            LineStorage::Shared { bytes, .. } => bytes.was_truncated(),
            LineStorage::Owned(_) => false,
        }
    }

    #[allow(unsafe_code)]
    pub fn as_str(&self) -> &str {
        match &self.storage {
            LineStorage::Owned(text) => text,
            LineStorage::Shared { bytes, start, end } => {
                let slice = &bytes.as_bytes()[*start..*end];
                // SAFETY: shared spans are built only after `ensure_utf8` accepts
                // the whole buffer, and they are split on ASCII CR/LF or a
                // 3-byte BOM, which are UTF-8 boundaries. Re-checking here
                // would scan a multi-megabyte line on every render.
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
