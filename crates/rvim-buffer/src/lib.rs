//! rvim-buffer: document model for RustVim.
//!
//! Mirrors Vim's `memline.c` / `buffer.c` at the semantic level: logical lines,
//! a monotonic `changedtick`, line-range edits that are general enough to
//! express every mutation, and file (de)serialisation for the unix/dos/mac
//! file formats.
//!
//! Opening a regular unencrypted file memory-maps it and stores each line as
//! a byte range into that map. A line is copied into its own `Rc<str>` only
//! when it is edited (or when it was created in memory). Encrypted files,
//! non-regular files, and mappings that fail fall back to a single read into
//! one shared buffer, still without a `String` per line.

pub mod blowfish_tables;
pub mod buffer;
pub mod crypt;
pub mod edit;
pub mod fileio;
pub mod line;

pub use buffer::{Buffer, BufferId, FileFormat};
pub use edit::RangeEdit;
pub use line::{Line, LineBacking};
