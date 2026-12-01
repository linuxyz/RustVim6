//! rvim-buffer: document model for RustVim.
//!
//! Mirrors Vim's `memline.c` / `buffer.c` at the semantic level: logical lines,
//! a monotonic `changedtick`, line-range edits that are general enough to
//! express every mutation, and file (de)serialisation for the unix/dos/mac
//! file formats.
//!
//! A regular unencrypted file larger than [`MMAP_SIZE_FLOOR`] is memory-mapped
//! and each line is a byte range into that map. The first `as_str` of a mapped
//! line copies that span into a private `Rc<str>` after a UTF-8 check, so a
//! later rewrite of the file cannot make the returned `&str` invalid. Files
//! at or under the floor, encrypted files, non-regular files, and mappings
//! that fail are read once into one shared buffer, still without a `String`
//! per line. A line is copied into its own `Rc<str>` when it is edited, when
//! that first mapped read happens, or when it was created in memory.

pub mod blowfish_tables;
pub mod buffer;
pub mod crypt;
pub mod edit;
pub mod fileio;
pub mod line;

pub use buffer::{Buffer, BufferId, FileFormat};
pub use edit::RangeEdit;
pub use fileio::MMAP_SIZE_FLOOR;
pub use line::{Line, LineBacking};
