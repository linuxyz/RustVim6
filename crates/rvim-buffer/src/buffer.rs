//! Buffer: one open document.

use std::path::{Path, PathBuf};

use rvim_core::text::{snap_byte, split_lines};
use rvim_core::{Col, Lineno, Pos, VimError, VimResult};

use crate::edit::RangeEdit;
use crate::fileio;
use crate::line::Line;

/// Handle identifying a buffer; equals Vim's `bufnr()`.
pub type BufferId = i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FileFormat {
    #[default]
    Unix,
    Dos,
    Mac,
}

impl FileFormat {
    pub fn vim_name(self) -> &'static str {
        match self {
            FileFormat::Unix => "unix",
            FileFormat::Dos => "dos",
            FileFormat::Mac => "mac",
        }
    }

    /// The default 'fileformat' for a fresh buffer, Vim's `DFLT_FF`
    /// (reference option.h: DOS on Windows, unix everywhere else).
    pub fn platform_default() -> Self {
        if cfg!(windows) {
            FileFormat::Dos
        } else {
            FileFormat::Unix
        }
    }

    pub fn parse(name: &str) -> VimResult<Self> {
        match name.to_ascii_lowercase().as_str() {
            "unix" => Ok(FileFormat::Unix),
            "dos" => Ok(FileFormat::Dos),
            "mac" => Ok(FileFormat::Mac),
            other => Err(VimError::invalid_argument(&format!("fileformat={other}"))),
        }
    }
}

#[derive(Debug)]
pub struct Buffer {
    pub id: BufferId,
    pub name: Option<PathBuf>,
    lines: Vec<Line>,
    changed: bool,
    changedtick: u64,
    fileformat: FileFormat,
    /// Whether the source file ended with a line terminator. Vim's default
    /// `'fixendofline'` means writes always terminate the last line anyway
    /// (bufwrite.c:2054-2062); the flag is informational until `'binary'` /
    /// `'nofixeol'` are modelled.
    final_newline: bool,
    /// UTF-8 byte-order mark was read / must be written ('bomb', fileio.c
    /// `check_for_bom` / bufwrite.c:1967).
    bomb: bool,
    /// Vim's `ML_EMPTY`: an empty buffer is written as a zero-byte file
    /// (bufwrite.c:1637 `if (buf->b_ml.ml_flags & ML_EMPTY) start = end + 1`).
    ml_empty: bool,
    readonly: bool,
    help: bool,
    /// The mapped file was truncated on disk. Unedited lines were dropped and
    /// must not be written back over that file. A different path is allowed.
    mapping_lost: bool,
    /// Canonical path of the mapping that was dropped, when `mapping_lost`.
    lost_path: Option<PathBuf>,
    /// Shown after a save that kept the surviving lines and skipped the rest.
    write_note: Option<String>,
    /// Identity of the file as read/written last, for Vim's W12 guard.
    stamp: Option<FileStamp>,
    /// Last cursor position remembered for this buffer.
    pub last_cursor: Pos,
}

/// Size and modification time of a buffer's file.
///
/// Vim refuses to overwrite a file that changed on disk after it was read
/// (W12) unless `!` is given. Recording this at load (and after every write)
/// is what makes that check possible; without it a concurrent edit is silently
/// clobbered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: Option<std::time::SystemTime>,
    len: u64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }
}

impl Buffer {
    /// A new, empty unnamed buffer containing a single empty line — Vim
    /// buffers are never line-less.
    pub fn new(id: BufferId) -> Self {
        Self {
            id,
            name: None,
            lines: vec![Line::empty()],
            changed: false,
            changedtick: 0,
            fileformat: FileFormat::platform_default(),
            final_newline: true,
            bomb: false,
            ml_empty: true,
            readonly: false,
            help: false,
            mapping_lost: false,
            lost_path: None,
            write_note: None,
            stamp: None,
            last_cursor: Pos::new(0, 0),
        }
    }

    /// Build a buffer from raw text, normalising line endings and detecting
    /// the source file format. A leading UTF-8 BOM is removed from the text
    /// and remembered on the buffer so `:write` can put it back
    /// (fileio.c:1486-1493 "Remove BOM from the text" / `b_p_bomb = TRUE`).
    pub fn from_text(id: BufferId, text: &str) -> Self {
        let mut buf = Self::new(id);
        // One copy of `text` into a shared buffer. Lines are ranges into that
        // copy, not a `String`/`Rc<str>` each. The input is already UTF-8.
        buf.adopt(fileio::prepare_from_str(text));
        buf
    }

    pub fn open(id: BufferId, path: &Path) -> VimResult<Self> {
        Ok(Self::open_crypt(id, path, "")?.0)
    }

    /// Open a file, decrypting it with `key` when it is Vim-encrypted.
    /// Returns the buffer and the method found in the file header.
    pub fn open_crypt(
        id: BufferId,
        path: &Path,
        key: &str,
    ) -> VimResult<(Self, Option<crate::crypt::CryptMethod>)> {
        match fileio::load_file(path, key)? {
            Some(loaded) => {
                let mut buf = Self::new(id);
                buf.adopt(fileio::prepare_text(loaded.bytes));
                buf.name = Some(path.to_path_buf());
                buf.changed = false;
                buf.stamp = FileStamp::of(path);
                Ok((buf, loaded.method))
            }
            None => {
                // ENOENT is not an error: Vim starts a new, empty and
                // unmodified buffer that `:write` will create
                // (fileio.c:500-512, `BF_NEW`). Other read errors stay E484.
                let mut buf = Self::new(id);
                buf.name = Some(path.to_path_buf());
                Ok((buf, None))
            }
        }
    }

    // --- basic accessors -------------------------------------------------

    pub fn line_count(&self) -> Lineno {
        self.lines.len()
    }

    pub fn line(&self, idx: Lineno) -> VimResult<&Line> {
        self.lines.get(idx).ok_or_else(|| {
            VimError::internal(format!(
                "line index {idx} out of range ({} lines)",
                self.lines.len()
            ))
        })
    }

    pub fn line_str(&self, idx: Lineno) -> VimResult<&str> {
        Ok(self.line(idx)?.as_str())
    }

    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    pub fn is_changed(&self) -> bool {
        self.changed
    }

    /// Override the modified flag without touching `b:changedtick`, matching
    /// `:set [no]modified` (option.c:3001, where 'modified' *is* `b_changed`).
    /// `changed()` itself (`change.c:145`) does not bump the tick either; the
    /// text change that set the flag already did.
    pub fn set_changed(&mut self, changed: bool) {
        self.changed = changed;
    }

    pub fn changedtick(&self) -> u64 {
        self.changedtick
    }

    pub fn fileformat(&self) -> FileFormat {
        self.fileformat
    }

    pub fn set_fileformat(&mut self, ff: FileFormat) {
        self.fileformat = ff;
    }

    pub fn is_bomb(&self) -> bool {
        self.bomb
    }

    pub fn set_bomb(&mut self, bomb: bool) {
        self.bomb = bomb;
    }

    /// True when this is Vim's "empty buffer" (ML_EMPTY): it has no text at all
    /// and `:write` must produce a zero-byte file (or a bare BOM when 'bomb' is
    /// set), not a newline.
    pub fn is_empty_buffer(&self) -> bool {
        self.ml_empty
    }

    pub fn set_empty_buffer(&mut self, empty: bool) {
        self.ml_empty = empty;
    }

    /// Help identity belongs to the buffer, so split/tag navigation retains it.
    pub fn is_help(&self) -> bool {
        self.help
    }
    pub fn set_help(&mut self, help: bool) {
        self.help = help;
    }

    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    pub fn set_readonly(&mut self, ro: bool) {
        self.readonly = ro;
    }

    pub fn has_final_newline(&self) -> bool {
        self.final_newline
    }

    pub fn set_final_newline(&mut self, v: bool) {
        self.final_newline = v;
    }

    /// Apply text prepared by the file loader. Does not touch the modified flag.
    fn adopt(&mut self, prepared: fileio::PreparedText) {
        self.fileformat = prepared.format;
        self.final_newline = prepared.final_newline;
        self.bomb = prepared.bomb;
        self.ml_empty = prepared.ml_empty;
        self.lines = prepared.lines;
        if self.lines.is_empty() {
            self.lines.push(Line::empty());
        }
    }

    /// Byte length of the memory map backing this buffer, when one is in use.
    pub fn mapped_file_len(&self) -> Option<usize> {
        self.lines.iter().find_map(|line| {
            if line.backing() == crate::LineBacking::Mmap {
                line.shared_byte_len()
            } else {
                None
            }
        })
    }

    pub fn display_name(&self) -> String {
        self.name
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "[No Name]".to_string())
    }

    // --- whole-document helpers -----------------------------------------

    /// Join all lines with `\n` (logical representation, file format applied
    /// only at write time).
    pub fn full_text(&self) -> String {
        let texts: Vec<&str> = self.lines.iter().map(|l| l.as_str()).collect();
        texts.join(
            "
",
        )
    }

    /// Vim's `getline()`: 1-based line number, `None` out of range.
    pub fn getline(&self, vim_lineno: usize) -> Option<String> {
        let idx = vim_lineno.checked_sub(1)?;
        self.lines.get(idx).map(|l| l.as_str().to_string())
    }

    // --- mutation --------------------------------------------------------

    fn touch(&mut self) {
        self.changed = true;
        self.changedtick += 1;
    }

    /// Apply a universal range edit, returning the recorded edit (which
    /// contains the `before` snapshot needed for undo).
    pub fn apply_edit(&mut self, edit: &RangeEdit) -> VimResult<()> {
        if edit.start > edit.end || edit.end > self.lines.len() {
            return Err(VimError::internal(format!(
                "invalid range edit [{}, {}) for {} lines",
                edit.start,
                edit.end,
                self.lines.len()
            )));
        }
        edit.apply(&mut self.lines);
        // ML_EMPTY tracking (memline.c): deleting the last line sets the flag,
        // while ml_append/ml_replace (inserting or replacing text) clear it.
        if self.lines.len() == 1 && self.lines[0].is_empty() {
            if edit.before.iter().any(|l| !l.is_empty()) {
                self.ml_empty = true;
            }
        } else {
            self.ml_empty = false;
        }
        self.touch();
        Ok(())
    }

    /// Convenience: replace half-open line range with new lines.
    pub fn replace_line_range(
        &mut self,
        start: Lineno,
        end: Lineno,
        after: Vec<String>,
    ) -> VimResult<RangeEdit> {
        let before: Vec<String> = self.lines[start..end.min(self.lines.len())]
            .iter()
            .map(|l| l.as_str().to_string())
            .collect();
        let edit = RangeEdit {
            start,
            end,
            before,
            after,
        };
        self.apply_edit(&edit)?;
        Ok(edit)
    }

    /// Insert raw text at a byte position (`Pos.col` is a byte offset, see
    /// rvim-core position.rs), splitting on newlines. A column that points
    /// inside a multi-byte character snaps back to that character's first
    /// byte. Returns the resulting range edit.
    pub fn insert_text(&mut self, pos: Pos, text: &str) -> VimResult<RangeEdit> {
        self.assert_line(pos.line)?;
        let line = self.lines[pos.line].as_str().to_string();
        let byte = snap_byte(&line, pos.col);
        let merged = format!("{}{}{}", &line[..byte], text, &line[byte..]);
        let pieces = split_lines(&merged);
        let mut after: Vec<String> = pieces.iter().map(|(t, _)| t.clone()).collect();
        // split_lines() follows the *file* convention, where a trailing newline
        // does not start another line. Inserting text is different: typing
        // <CR> at the end of a line must leave an empty line after the split
        // (edit.c ins_eol), so the trailing empty piece is added back here.
        if merged.ends_with('\n') {
            after.push(String::new());
        }
        self.replace_line_range(pos.line, pos.line + 1, after)
    }

    /// Delete `count` characters starting at a byte position (`Pos.col` is a
    /// byte offset; a mid-character offset snaps back to the char start).
    /// Never crosses past the line end in M1; newline joining is handled by the
    /// normal layer with explicit range edits. Returns the deleted text and the
    /// edit.
    pub fn delete_chars(&mut self, pos: Pos, count: usize) -> VimResult<(String, RangeEdit)> {
        self.assert_line(pos.line)?;
        let line = self.lines[pos.line].as_str().to_string();
        let byte = snap_byte(&line, pos.col);
        let mut removed = String::new();
        let mut end_byte = byte;
        for ch in line[byte..].chars().take(count) {
            removed.push(ch);
            end_byte += ch.len_utf8();
        }
        let merged = format!("{}{}", &line[..byte], &line[end_byte..]);
        let edit = self.replace_line_range(pos.line, pos.line + 1, vec![merged])?;
        Ok((removed, edit))
    }

    /// Replace the text of one line wholesale (used by `:setline` etc.).
    pub fn set_line_text(&mut self, idx: Lineno, text: String) -> VimResult<RangeEdit> {
        self.assert_line(idx)?;
        self.replace_line_range(idx, idx + 1, vec![text])
    }

    pub fn append_lines(
        &mut self,
        after_line: Lineno,
        new_lines: Vec<String>,
    ) -> VimResult<RangeEdit> {
        let at = (after_line + 1).min(self.lines.len());
        self.replace_line_range(at, at, new_lines)
    }

    // --- persistence -----------------------------------------------------

    pub fn save(&mut self, path: &Path, bang: bool) -> VimResult<()> {
        if self.readonly && !bang {
            return Err(VimError::read_only());
        }
        self.write_note = None;
        self.prepare_overwrite(path)?;
        self.check_external_change(path, bang)?;
        fileio::write_file(path, self).inspect_err(|_| self.write_note = None)?;
        self.record_partial_write(path);
        self.name = Some(path.to_path_buf());
        self.stamp = FileStamp::of(path);
        self.changed = false;
        Ok(())
    }

    /// Save encrypted with `key`/`method` (Vim's `:set key=` + `:w`).
    pub fn save_crypt(
        &mut self,
        path: &Path,
        bang: bool,
        key: &str,
        method: crate::crypt::CryptMethod,
    ) -> VimResult<()> {
        if self.readonly && !bang {
            return Err(VimError::read_only());
        }
        self.write_note = None;
        self.prepare_overwrite(path)?;
        self.check_external_change(path, bang)?;
        fileio::write_file_crypt(path, self, key, method)
            .inspect_err(|_| self.write_note = None)?;
        self.record_partial_write(path);
        self.name = Some(path.to_path_buf());
        self.stamp = FileStamp::of(path);
        self.changed = false;
        Ok(())
    }

    /// Vim's "file changed since reading it" guard (W12).
    ///
    /// Only the file this buffer was read from is protected: `:w other` writes
    /// a different path and is always allowed. `!` overrides, as in Vim.
    fn check_external_change(&self, path: &Path, bang: bool) -> VimResult<()> {
        if bang {
            return Ok(());
        }
        let Some(recorded) = self.stamp else {
            return Ok(());
        };
        if self.name.as_deref() != Some(path) {
            return Ok(());
        }
        let Some(current) = FileStamp::of(path) else {
            // The file disappeared: writing recreates it, which is harmless.
            return Ok(());
        };
        if current != recorded {
            return Err(VimError::new(
                "W12",
                format!(
                    "File \"{}\" has changed since reading it (add ! to override)",
                    path.display()
                ),
            ));
        }
        Ok(())
    }

    /// A note from the last successful save, if unedited mapped lines were
    /// dropped and the rest was written somewhere else.
    pub fn take_write_note(&mut self) -> Option<String> {
        self.write_note.take()
    }

    /// Drop a mapping that the next write would truncate, or copy it out first.
    ///
    /// Overwriting the truncated file is refused. `:w other` is allowed: the
    /// lines already edited are still in the buffer, and the caller reports
    /// [`Self::take_write_note`].
    fn prepare_overwrite(&mut self, path: &Path) -> VimResult<()> {
        if self.mapping_lost && self.path_is_lost_file(path) {
            return Err(lost_mapping_error());
        }
        if self.abandon_truncated_mapping() && self.path_is_lost_file(path) {
            return Err(lost_mapping_error());
        }
        // The W10 note is recorded only after the write succeeds. Setting it
        // here would survive a failed write and attach to a later save.
        self.release_mapping_for_overwrite(path);
        Ok(())
    }

    fn record_partial_write(&mut self, path: &Path) {
        if self.mapping_lost && !self.path_is_lost_file(path) {
            self.write_note = Some(
                "W10: Mapped file was truncated; unedited lines were dropped, writing the surviving text"
                    .to_string(),
            );
        }
    }

    fn path_is_lost_file(&self, path: &Path) -> bool {
        self.lost_path
            .as_deref()
            .is_some_and(|lost| paths_same(lost, path))
    }

    /// Copy mapped lines of `path` into private strings and drop the map.
    ///
    /// Replacing that file while it is mapped truncates the view out from
    /// under the lines (SIGBUS on Linux, a sharing violation on Windows).
    /// Each line is snapshotted with a UTF-8 check, not re-read as `&str`
    /// from the mapping.
    fn release_mapping_for_overwrite(&mut self, path: &Path) {
        let Some(src) = self.lines.iter().find_map(|line| line.mapped_bytes()) else {
            return;
        };
        if !src.same_file(path) {
            return;
        }
        for line in &mut self.lines {
            line.detach_from_map();
        }
    }

    /// True when this buffer's mapping was truncated on disk. Replaces mapped
    /// lines with empty owned lines without reading the map. Owned edits are
    /// kept. A second call is a no-op so the warning is reported once.
    ///
    /// The file is statted once. Every mapped line shares that one mapping.
    pub fn abandon_truncated_mapping(&mut self) -> bool {
        if self.mapping_lost {
            return false;
        }
        let Some(mapped) = self.lines.iter().find_map(|line| line.mapped_bytes()) else {
            return false;
        };
        if !mapped.was_truncated() {
            return false;
        }
        self.mapping_lost = true;
        self.lost_path = mapped
            .mapped_path()
            .map(Path::to_path_buf)
            .or_else(|| self.name.clone());
        for line in &mut self.lines {
            if line.backing() == crate::LineBacking::Mmap {
                *line = Line::new("");
            }
        }
        true
    }

    /// Save to the buffer's own `name` (`:w` without arguments).
    pub fn save_named(&mut self, bang: bool) -> VimResult<()> {
        let path = self.name.clone().ok_or_else(VimError::no_name)?;
        self.save(&path, bang)
    }

    // --- position validation --------------------------------------------

    pub fn assert_line(&self, line: Lineno) -> VimResult<()> {
        if line >= self.lines.len() {
            return Err(VimError::internal(format!(
                "line {line} out of range ({} lines)",
                self.lines.len()
            )));
        }
        Ok(())
    }

    /// Clamp a cursor position to valid line/column boundaries (snapping a
    /// byte column that lands inside a multi-byte character back to its start).
    pub fn clamp_pos(&self, mut pos: Pos) -> Pos {
        if self.lines.is_empty() {
            return Pos::new(0, 0);
        }
        pos.line = pos.line.min(self.lines.len() - 1);
        let line = self.lines[pos.line].as_str();
        pos.col = snap_byte(line, pos.col);
        pos
    }

    /// Byte offset of the first non-blank character on a line (`^` motion).
    pub fn first_nonblank_byte(&self, line: Lineno) -> VimResult<Col> {
        let text = self.line_str(line)?;
        let idx = text
            .char_indices()
            .find_map(|(i, ch)| (!rvim_core::charclass::is_blank(ch)).then_some(i))
            .unwrap_or(0);
        Ok(idx)
    }
}

fn lost_mapping_error() -> VimError {
    VimError::new(
        "E212",
        "File was truncated while mapped; unedited lines were dropped and not written",
    )
}

/// True when `left` and `right` name the same existing file, or the same path.
fn paths_same(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (std::fs::metadata(left), std::fs::metadata(right)) {
            if a.dev() == b.dev() && a.ino() == b.ino() {
                return true;
            }
        }
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}
