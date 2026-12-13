//! File reading/writing and the unix/dos/mac line-ending model.
//!
//! A regular, unencrypted file larger than [`MMAP_SIZE_FLOOR`] is opened with
//! a read-only memory map. Line breaks are indexed in place, so that path
//! does not allocate a `Vec<u8>` of the contents, a second normalised copy, or
//! an `Rc<str>` per line. Files at or under the floor, empty files, encrypted
//! files, non-regular files (fifo, device), and a failed mapping use a single
//! `read` into one shared buffer and are indexed the same way. A directory is
//! an error on every platform. Encrypted files are decrypted into that one
//! buffer first.
//!
//! Copies that remain on purpose: saving serialises the buffer, `:read` still
//! returns an owned `String`, and an edit copies the lines it touches (the
//! undo record stores those lines as `String`s). A concurrent truncate of a
//! mapped file is undefined.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rvim_core::{VimError, VimResult};

use crate::buffer::{Buffer, FileFormat};
use crate::crypt::{self, CryptMethod};
use crate::line::{FileBytes, Line};

/// UTF-8 byte-order mark (`U+FEFF` encoded as EF BB BF).
const UTF8_BOM: char = '\u{feff}';

/// Size floor for memory-mapped opens.
///
/// A regular unencrypted file is mapped only when it is strictly larger than
/// this. A file of this size or smaller is read once into a shared buffer.
pub const MMAP_SIZE_FLOOR: u64 = 64 * 1024 * 1024;

/// Split an optional leading UTF-8 BOM off the raw file text.
///
/// Vim detects the BOM at the start of the file, removes it from the text and
/// remembers it in 'bomb' so `:write` can put it back (fileio.c:1482-1493,
/// `check_for_bom` in fileio.c:3264).
pub fn split_bom(raw: &str) -> (bool, &str) {
    match raw.strip_prefix(UTF8_BOM) {
        Some(rest) => (true, rest),
        None => (false, raw),
    }
}

/// Bytes plus the encryption method that produced them (`None` when the file
/// was stored in plaintext).
pub(crate) struct LoadedFile {
    pub bytes: Rc<FileBytes>,
    pub method: Option<CryptMethod>,
}

/// A buffer's text after BOM stripping and line-break indexing.
///
/// `lines` are ranges into `bytes` (or one empty owned line when the file has
/// no text). No line owns a private copy of its characters.
pub(crate) struct PreparedText {
    pub format: FileFormat,
    pub final_newline: bool,
    pub bomb: bool,
    pub ml_empty: bool,
    pub lines: Vec<Line>,
}

/// Open `path` for the buffer.
///
/// `Ok(None)` means the file does not exist, which Vim treats as a new empty
/// buffer rather than an error (fileio.c:500-512). A directory is `E484` even
/// when the platform reports it as not found.
pub(crate) fn load_file(path: &Path, key: &str) -> VimResult<Option<LoadedFile>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        // Windows `CreateFile` on a directory fails with `ERROR_PATH_NOT_FOUND`,
        // the same `ErrorKind` as a missing path. `is_dir` still sees it via
        // file attributes, so a directory stays an error and a missing path
        // stays a new buffer. Unix opens a directory successfully and rejects
        // it from the metadata below.
        Err(err) if err.kind() == ErrorKind::NotFound && path.is_dir() => {
            return Err(directory_error(path));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(open_error(path, &err)),
    };
    let meta = file.metadata().map_err(|err| open_error(path, &err))?;
    if meta.is_dir() {
        return Err(directory_error(path));
    }
    let len = meta.len();
    // Map only a regular, unencrypted file above the floor. A zero-length map
    // fails on Linux, procfs files often report size 0 while still having
    // bytes to read, and non-regular files (fifos, devices) are not mapped.
    // An encrypted body has to be copied out by the cipher anyway.
    let try_map = meta.is_file()
        && len > MMAP_SIZE_FLOOR
        && len <= isize::MAX as u64
        && !crypt_header_blocks_mmap(&mut file);
    if try_map {
        if let Ok(map) = map_readonly(&file) {
            return Ok(Some(finish_load(
                path,
                key,
                FileBytes::mapped(map, path, &meta),
            )?));
        }
        // The magic peek rewinds. Do it again in case mapping moved nothing
        // but a partial read did.
        let _ = file.seek(SeekFrom::Start(0));
    }
    let mut data = Vec::new();
    if meta.is_file() && len > 0 && len <= usize::MAX as u64 {
        // One allocation for the single read. A later grow only happens if
        // the file got larger after `metadata`.
        data.try_reserve_exact(len as usize)
            .map_err(|err| open_error(path, &std::io::Error::other(err)))?;
    }
    file.read_to_end(&mut data)
        .map_err(|err| open_error(path, &err))?;
    Ok(Some(finish_load(path, key, FileBytes::owned(data))?))
}

/// True when the file starts with Vim's encryption magic.
///
/// The cursor is rewound to the start either way, so a following `read` sees
/// the whole file. Mapping is skipped for these files.
fn crypt_header_blocks_mmap(file: &mut File) -> bool {
    let mut magic = [0u8; 9];
    let mut filled = 0usize;
    while filled < magic.len() {
        match file.read(&mut magic[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = file.seek(SeekFrom::Start(0));
    filled == magic.len() && &magic == b"VimCrypt~"
}

/// Map `file` read-only.
///
/// The file descriptor is not written, and edits copy a line out of the map
/// before replacing it. Dropping `file` afterwards is safe: the mapping keeps
/// the pages. Another process truncating the file while it is mapped is
/// undefined (SIGBUS on Unix) and is a documented limit of this open path.
#[allow(unsafe_code)]
fn map_readonly(file: &File) -> std::io::Result<memmap2::Mmap> {
    // SAFETY: `file` was opened read-only and this map is never mutated.
    // See the comment on the function.
    unsafe { memmap2::Mmap::map(file) }
}

fn finish_load(path: &Path, key: &str, bytes: FileBytes) -> VimResult<LoadedFile> {
    // Plaintext must not go through `decrypt_if_needed`: that copies the
    // whole buffer even when the magic is absent.
    if bytes.as_bytes().starts_with(b"VimCrypt~") {
        let (plain, method) = crypt::decrypt_if_needed(bytes.as_bytes(), key)?;
        ensure_utf8(path, &plain)?;
        return Ok(LoadedFile {
            bytes: Rc::new(FileBytes::owned(plain)),
            method,
        });
    }
    ensure_utf8(path, bytes.as_bytes())?;
    Ok(LoadedFile {
        bytes: Rc::new(bytes),
        method: None,
    })
}

fn open_error(path: &Path, err: &std::io::Error) -> VimError {
    VimError::new("E484", format!("Can't open file {}: {err}", path.display()))
}

fn directory_error(path: &Path) -> VimError {
    VimError::new(
        "E484",
        format!("Can't open file {}: is a directory", path.display()),
    )
}

fn ensure_utf8(path: &Path, bytes: &[u8]) -> VimResult<()> {
    std::str::from_utf8(bytes).map(|_| ()).map_err(|err| {
        VimError::new(
            "E474",
            format!("Invalid UTF-8 in {}: {err}", path.display()),
        )
    })
}

/// Index `text` the way [`Buffer::from_text`] does, with one copy of the input
/// and no per-line `String`.
pub(crate) fn prepare_from_str(text: &str) -> PreparedText {
    prepare_text(Rc::new(FileBytes::owned(text.as_bytes().to_vec())))
}

pub(crate) fn prepare_text(bytes: Rc<FileBytes>) -> PreparedText {
    let (bomb, offset, format, final_newline, ml_empty, spans) = {
        let raw = bytes.as_bytes();
        debug_assert!(
            std::str::from_utf8(raw).is_ok(),
            "caller validates UTF-8 before indexing"
        );
        let (bomb, offset) = split_bom_bytes(raw);
        let body = &raw[offset..];
        let indexed = index_body(body);
        (
            bomb,
            offset,
            indexed.format,
            indexed.final_newline,
            body.is_empty(),
            indexed.spans,
        )
    };
    let lines = if ml_empty {
        vec![Line::empty()]
    } else {
        spans
            .into_iter()
            .map(|(start, end)| Line::shared(Rc::clone(&bytes), offset + start, offset + end))
            .collect()
    };
    PreparedText {
        format,
        final_newline,
        bomb,
        ml_empty,
        lines,
    }
}

fn split_bom_bytes(raw: &[u8]) -> (bool, usize) {
    const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
    if raw.starts_with(&BOM) {
        (true, BOM.len())
    } else {
        (false, 0)
    }
}

struct IndexedBody {
    format: FileFormat,
    final_newline: bool,
    spans: Vec<(usize, usize)>,
}

/// Detect the file format the same way [`normalise_input`] does, then record
/// each line as a range that excludes the terminator.
///
/// DOS (`\r\n` present): `\n` separates lines and a `\r` immediately before
/// that `\n` is the CR of CRLF, not line text. A lone `\r` stays in the line.
/// Mac (a `\r` and no `\r\n`): both `\r` and `\n` separate lines, because
/// normalising `\r` to `\n` leaves existing `\n` as breaks too.
/// Unix: only `\n` separates lines.
fn index_body(body: &[u8]) -> IndexedBody {
    let format = detect_format(body);
    let mut spans = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < body.len() {
        let byte = body[i];
        let is_break = match format {
            FileFormat::Mac => byte == b'\n' || byte == b'\r',
            FileFormat::Unix | FileFormat::Dos => byte == b'\n',
        };
        if is_break {
            let mut end = i;
            if format == FileFormat::Dos && end > start && body[end - 1] == b'\r' {
                end -= 1;
            }
            spans.push((start, end));
            start = i + 1;
        }
        i += 1;
    }
    if start < body.len() || spans.is_empty() {
        spans.push((start, body.len()));
    }
    let final_newline = match format {
        FileFormat::Unix | FileFormat::Dos => body.ends_with(b"\n"),
        FileFormat::Mac => body.ends_with(b"\n") || body.ends_with(b"\r"),
    };
    IndexedBody {
        format,
        final_newline,
        spans,
    }
}

fn detect_format(body: &[u8]) -> FileFormat {
    let mut saw_cr = false;
    let mut i = 0usize;
    while i < body.len() {
        if body[i] == b'\n' && i > 0 && body[i - 1] == b'\r' {
            return FileFormat::Dos;
        }
        if body[i] == b'\r' {
            saw_cr = true;
        }
        i += 1;
    }
    if saw_cr {
        FileFormat::Mac
    } else {
        FileFormat::Unix
    }
}

/// Inspect raw text, return the detected format, normalised LF text and
/// whether the input ended with a line terminator.
pub fn normalise_input(raw: &str) -> (FileFormat, String, bool) {
    let has_crlf = raw.contains("\r\n");
    let has_lone_cr = raw.contains('\r') && !has_crlf;
    let format = if has_crlf {
        FileFormat::Dos
    } else if has_lone_cr {
        FileFormat::Mac
    } else {
        FileFormat::Unix
    };
    let normalised = if has_crlf {
        raw.replace("\r\n", "\n")
    } else if has_lone_cr {
        raw.replace('\r', "\n")
    } else {
        raw.to_string()
    };
    let final_nl = normalised.ends_with('\n');
    (format, normalised, final_nl)
}

/// Read a file as UTF-8. `Ok(None)` means the file does not exist, which Vim
/// treats as a new (empty) buffer rather than an error (fileio.c:500-512).
///
/// This is the owned-string API (`:read` and callers that want the raw text).
/// It copies the bytes into a `String` once. [`Buffer::open`](crate::Buffer::open)
/// does not use it.
pub fn read_file_opt(path: &Path) -> VimResult<Option<String>> {
    Ok(read_file_opt_crypt(path, "")?.map(|(text, _)| text))
}

/// Read a file, decrypting it when it starts with a Vim encryption header.
/// Returns the raw text (BOM and original line endings included) plus the
/// method that was used (`None` for a plain file).
pub fn read_file_opt_crypt(
    path: &Path,
    key: &str,
) -> VimResult<Option<(String, Option<CryptMethod>)>> {
    let Some(loaded) = load_file(path, key)? else {
        return Ok(None);
    };
    let vec = match Rc::try_unwrap(loaded.bytes) {
        Ok(bytes) => bytes.into_vec(),
        Err(bytes) => bytes.as_bytes().to_vec(),
    };
    // `load_file` already rejected invalid UTF-8. `from_utf8` moves `vec`.
    let text = String::from_utf8(vec).map_err(|err| {
        VimError::new(
            "E474",
            format!("Invalid UTF-8 in {}: {err}", path.display()),
        )
    })?;
    Ok(Some((text, loaded.method)))
}

/// Read a file as UTF-8, reporting a missing file as E484.
pub fn read_file(path: &Path) -> VimResult<String> {
    read_file_opt(path)?.ok_or_else(|| {
        VimError::new(
            "E484",
            format!("Can't open file {}: file not found", path.display()),
        )
    })
}

/// Serialise the buffer to disk using its 'fileformat'/'bomb' state.
///
/// An empty buffer (Vim's `ML_EMPTY`) is written as a zero-byte file, not as a
/// lone newline; a BOM is still emitted for such a buffer when 'bomb' is set
/// (bufwrite.c:1637, :1967).
///
/// The last line is always terminated: Vim only omits the final EOL when
/// `'binary'` or (`'nofixeol'` *and* `'noeol'`) are in effect
/// (bufwrite.c:2054-2062); RustVim does not model those options, so the
/// default `'fixendofline'` behaviour applies — a file read without a trailing
/// newline gains one when written back.
/// Stream the buffer to `path`.
///
/// The bytes are written to a sibling temporary file and then moved into
/// place, so a crash mid-write does not truncate the previous file. The
/// temporary file takes the destination's mode (and, where the platform
/// allows, owner and xattrs) before the move. A symlink is followed: the
/// link itself stays, and the target file is replaced. On Unix a hard-linked
/// destination is overwritten in place so the other names keep the new bytes.
/// On Windows the destination is not deleted before the replacement succeeds.
/// [`Buffer::save`](crate::Buffer::save) drops a mapping of `path` first.
pub fn write_file(path: &Path, buffer: &Buffer) -> VimResult<()> {
    write_all_atomic(path, |out| write_buffer_contents(buffer, out))
}

fn write_all_atomic(
    path: &Path,
    write_body: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
) -> VimResult<()> {
    let dest = follow_symlink(path).map_err(|err| write_error(path, &err))?;
    if dest.is_dir() {
        return Err(write_error(
            &dest,
            &std::io::Error::new(ErrorKind::IsADirectory, "is a directory"),
        ));
    }
    let tmp = temp_sibling(&dest);
    // A new file keeps the umask-derived mode (0o666 -> e.g. 0o644); replacing
    // an existing file copies that file's mode instead, so the temp starts
    // private.
    let dest_exists = dest.is_file();
    let result = (|| -> VimResult<()> {
        let file = create_temp(&tmp, dest_exists).map_err(|err| write_error(&tmp, &err))?;
        let mut out = std::io::BufWriter::new(file);
        write_body(&mut out).map_err(|err| write_error(&tmp, &err))?;
        out.flush().map_err(|err| write_error(&tmp, &err))?;
        // Durability: only publish data that reached the disk. Without this a
        // crash after the rename could leave an empty file with the previous
        // content already replaced.
        out.get_ref()
            .sync_all()
            .map_err(|err| write_error(&tmp, &err))?;
        // Close the temp before the replace. Windows `ReplaceFileW` requires it.
        drop(out);
        apply_dest_metadata(&tmp, &dest).map_err(|err| write_error(&tmp, &err))?;
        replace_file(&tmp, &dest).map_err(|err| write_error(&dest, &err))?;
        sync_parent_dir(&dest);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Flush the directory entry after a rename on Unix.
///
/// The rename itself is atomic, but the name change is only durable once the
/// containing directory is synced. Failures are ignored: not every platform or
/// filesystem allows opening a directory for sync.
#[cfg(unix)]
fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) {}

/// The file a write should change. A symlink is followed so the link stays
/// and the target's bytes are replaced. A missing path is used as given.
fn follow_symlink(path: &Path) -> std::io::Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => fs::canonicalize(path),
        Ok(_) => Ok(path.to_path_buf()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(err) => Err(err),
    }
}

fn create_temp(tmp: &Path, dest_exists: bool) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Replacing an existing file: keep the temp private until
        // `apply_dest_metadata` chmods it to the destination mode. A brand new
        // file asks for 0o666 so the process umask decides (0644 by default,
        // like `open()` in Vim) instead of the old private 0600.
        opts.mode(if dest_exists { 0o600 } else { 0o666 });
    }
    #[cfg(not(unix))]
    let _ = dest_exists;
    opts.open(tmp)
}

fn apply_dest_metadata(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    let meta = match fs::metadata(dest) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, chown};
        // chown clears setuid and setgid. Copy the owner first, then chmod
        // the mode that was on the destination, including those bits.
        // A process that does not own the file cannot change the owner.
        let _ = chown(tmp, Some(meta.uid()), Some(meta.gid()));
    }
    fs::set_permissions(tmp, meta.permissions())?;
    #[cfg(target_os = "linux")]
    copy_xattrs(dest, tmp);
    Ok(())
}

fn temp_sibling(path: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("buffer");
    path.with_file_name(format!(".{name}.{}.{nanos}.rvimtmp", std::process::id()))
}

fn replace_file(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Keep the inode when other names still point at it. A rename would
        // leave those names on the previous bytes.
        if fs::metadata(dest).is_ok_and(|meta| meta.nlink() > 1) {
            overwrite_in_place(tmp, dest)
        } else {
            fs::rename(tmp, dest)
        }
    }
    #[cfg(windows)]
    {
        // `ReplaceFileW` keeps `dest` until the replacement has succeeded.
        // Deleting it first would lose the old file if the rename then failed.
        if fs::symlink_metadata(dest).is_ok() {
            replace_file_w(dest, tmp)
        } else {
            fs::rename(tmp, dest)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::rename(tmp, dest)
    }
}

/// Copy `tmp` onto the existing inode `dest`, then delete `tmp`.
#[cfg(unix)]
fn overwrite_in_place(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    let mut input = File::open(tmp)?;
    let mut output = OpenOptions::new().write(true).open(dest)?;
    let copied = std::io::copy(&mut input, &mut output)?;
    output.set_len(copied)?;
    drop(output);
    drop(input);
    fs::remove_file(tmp)
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn replace_file_w(dest: &Path, tmp: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    const REPLACEFILE_IGNORE_MERGE_ERRORS: u32 = 0x0000_0002;
    const REPLACEFILE_IGNORE_ACL_ERRORS: u32 = 0x0000_0004;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ReplaceFileW(
            replaced: *const u16,
            replacement: *const u16,
            backup: *const u16,
            flags: u32,
            exclude: *mut core::ffi::c_void,
            reserved: *mut core::ffi::c_void,
        ) -> i32;
    }
    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }
    let dest_w = wide(dest);
    let tmp_w = wide(tmp);
    let ok = unsafe {
        ReplaceFileW(
            dest_w.as_ptr(),
            tmp_w.as_ptr(),
            core::ptr::null(),
            REPLACEFILE_IGNORE_MERGE_ERRORS | REPLACEFILE_IGNORE_ACL_ERRORS,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Copy Linux extended attributes, including the POSIX ACL xattrs.
///
/// Failures are ignored: a filesystem without xattrs, or an attribute the
/// process may not set, must not fail the write.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn copy_xattrs(from: &Path, to: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Some(from) = CString::new(from.as_os_str().as_bytes()).ok() else {
        return;
    };
    let Some(to) = CString::new(to.as_os_str().as_bytes()).ok() else {
        return;
    };
    let size = unsafe { libc::listxattr(from.as_ptr(), core::ptr::null_mut(), 0) };
    if size <= 0 {
        return;
    }
    let mut names = vec![0u8; size as usize];
    let size = unsafe {
        libc::listxattr(
            from.as_ptr(),
            names.as_mut_ptr().cast::<libc::c_char>(),
            names.len(),
        )
    };
    if size <= 0 {
        return;
    }
    names.truncate(size as usize);
    for name in names.split(|byte| *byte == 0) {
        if name.is_empty() {
            continue;
        }
        let Ok(name) = CString::new(name) else {
            continue;
        };
        let value_size =
            unsafe { libc::getxattr(from.as_ptr(), name.as_ptr(), core::ptr::null_mut(), 0) };
        if value_size < 0 {
            continue;
        }
        let mut value = vec![0u8; value_size as usize];
        let got = unsafe {
            libc::getxattr(
                from.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast::<libc::c_void>(),
                value.len(),
            )
        };
        if got < 0 {
            continue;
        }
        value.truncate(got as usize);
        let _ = unsafe {
            libc::setxattr(
                to.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast::<libc::c_void>(),
                value.len(),
                0,
            )
        };
    }
}

fn write_error(path: &Path, err: &std::io::Error) -> VimError {
    VimError::new(
        "E212",
        format!("Can't open file for writing: {}: {err}", path.display()),
    )
}

/// Stream the bytes `:write` stores (BOM + lines + EOLs) without a second
/// full-buffer `Vec`. `Vec<u8>` implements `Write` and never fails here.
fn write_buffer_contents(buffer: &Buffer, out: &mut dyn Write) -> std::io::Result<()> {
    if buffer.is_bomb() {
        out.write_all(&[0xEF, 0xBB, 0xBF])?;
    }
    if !buffer.is_empty_buffer() {
        let format = buffer.fileformat();
        for line in buffer.lines() {
            out.write_all(line.as_str().as_bytes())?;
            match format {
                FileFormat::Unix => out.write_all(b"\n")?,
                FileFormat::Dos => out.write_all(b"\r\n")?,
                FileFormat::Mac => out.write_all(b"\r")?,
            }
        }
    }
    Ok(())
}

/// Write a file using Vim's encryption format.
pub fn write_file_crypt(
    path: &Path,
    buffer: &Buffer,
    key: &str,
    method: CryptMethod,
) -> VimResult<()> {
    // The cipher needs a contiguous plaintext. Reading it here is safe only
    // when `path` is not still mapped; `Buffer::save_crypt` releases that
    // mapping first. The ciphertext is then renamed into place.
    let body = crypt::encrypt(&serialize_buffer(buffer), key, method);
    write_all_atomic(path, |out| out.write_all(&body))
}

/// The exact bytes `:write` stores for `buffer` (BOM + lines + EOLs).
///
/// Encryption and callers that need the bytes in memory use this. A plain
/// `:write` streams through [`write_file`] instead.
pub fn serialize_buffer(buffer: &Buffer) -> Vec<u8> {
    let mut body = Vec::new();
    let _ = write_buffer_contents(buffer, &mut body);
    body
}

/// Logical lines of a file, for `:read`.
///
/// Uses the same open path as a buffer (mmap above the floor, one read
/// otherwise, decrypt when required) and returns one `String` per line that
/// will be inserted. An empty file yields an empty vector, not a blank line.
/// A leading UTF-8 BOM is stripped from the inserted text, the same way a
/// buffer load removes it (fileio.c `check_for_bom`); the current buffer's
/// `'bomb'` flag is left unchanged. `Ok(None)` means the file does not exist.
pub fn read_logical_lines(path: &Path, key: &str) -> VimResult<Option<Vec<String>>> {
    let Some(loaded) = load_file(path, key)? else {
        return Ok(None);
    };
    let prepared = prepare_text(loaded.bytes);
    if prepared.ml_empty {
        return Ok(Some(Vec::new()));
    }
    Ok(Some(
        prepared
            .lines
            .iter()
            .map(|line| line.as_str().to_string())
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn detect_formats() {
        assert_eq!(normalise_input("a\r\nb\r\n").0, FileFormat::Dos);
        assert_eq!(normalise_input("a\rb\r").0, FileFormat::Mac);
        assert_eq!(normalise_input("a\nb\n").0, FileFormat::Unix);
        let (_, text, nl) = normalise_input("a\r\nb");
        assert_eq!(text, "a\nb");
        assert!(!nl);
    }

    #[test]
    fn roundtrip_formats() {
        for ff in [FileFormat::Unix, FileFormat::Dos, FileFormat::Mac] {
            let mut buf = Buffer::from_text(1, "one\ntwo");
            buf.set_fileformat(ff);
            let path = std::env::temp_dir().join(format!("rvim_test_{}.txt", ff.vim_name()));
            write_file(&path, &buf).unwrap();
            let raw = read_file(&path).unwrap();
            let expected = match ff {
                FileFormat::Unix => "one\ntwo\n",
                FileFormat::Dos => "one\r\ntwo\r\n",
                FileFormat::Mac => "one\rtwo\r",
            };
            assert_eq!(raw, expected, "format {}", ff.vim_name());
            let _ = fs::remove_file(&path);
        }
    }

    #[test]
    fn write_adds_final_eol_when_source_had_none() {
        // Vim's default 'fixendofline' is on: a buffer read from a file without
        // a trailing newline is written back *with* one (bufwrite.c:2054-2062).
        let buf = Buffer::from_text(1, "alpha\nbeta");
        assert!(!buf.has_final_newline(), "source really had no final EOL");
        let path = std::env::temp_dir().join("rvim_fixeol.txt");
        write_file(&path, &buf).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"alpha\nbeta\n");
        // ... and reading it back now reports a final EOL.
        assert!(read_file(&path).unwrap().ends_with('\n'));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn bom_is_split_off_and_reemitted() {
        let (bomb, rest) = split_bom("\u{feff}alpha\nbeta\n");
        assert!(bomb);
        assert_eq!(rest, "alpha\nbeta\n");
        assert_eq!(split_bom("alpha"), (false, "alpha"));

        let buf = Buffer::from_text(1, "\u{feff}alpha\nbeta\n");
        assert!(buf.is_bomb());
        assert_eq!(buf.getline(1), Some("alpha".to_string()));
        let path = std::env::temp_dir().join("rvim_bom_roundtrip.txt");
        write_file(&path, &buf).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..3], &[0xEF, 0xBB, 0xBF]);
        assert_eq!(&bytes[3..], b"alpha\nbeta\n");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn empty_buffer_writes_zero_bytes_but_bomb_still_written() {
        let path = std::env::temp_dir().join("rvim_empty_write.txt");
        let buf = Buffer::new(1);
        write_file(&path, &buf).unwrap();
        assert_eq!(fs::read(&path).unwrap(), Vec::<u8>::new());

        let mut bomb = Buffer::new(1);
        bomb.set_bomb(true);
        write_file(&path, &bomb).unwrap();
        assert_eq!(fs::read(&path).unwrap(), vec![0xEF, 0xBB, 0xBF]);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn indexed_lines_match_normalised_split() {
        let samples = [
            "",
            "\n",
            "a",
            "a\n",
            "a\nb",
            "a\nb\n",
            "a\n\nb\n",
            "\n\n",
            "a\r\nb\r\n",
            "a\r\nb",
            "\r\n",
            "a\r\n\r\nb",
            "a\r\nb\nc\r\n",
            "a\rb\rc\r\n",
            "\r\n\r",
            "a\rb\r",
            "a\rb",
            "\r",
            "a\n\rb",
            "a\rb\nc\r",
            "\u{feff}alpha\nbeta\n",
            "\u{feff}",
            "\u{feff}\n",
            "é\nあ\n",
            "a\r\nb\rc",
            "\0a\n\0b",
        ];
        for sample in samples {
            let buf = Buffer::from_text(1, sample);
            let (bomb, text) = split_bom(sample);
            let (format, normalised, final_nl) = normalise_input(text);
            let parsed = rvim_core::text::split_lines(&normalised);
            assert_eq!(buf.is_bomb(), bomb, "{sample:?}");
            assert_eq!(buf.fileformat(), format, "{sample:?}");
            assert_eq!(buf.has_final_newline(), final_nl, "{sample:?}");
            assert_eq!(buf.is_empty_buffer(), text.is_empty(), "{sample:?}");
            assert_eq!(buf.line_count(), parsed.len(), "{sample:?}");
            for (i, (line, _)) in parsed.iter().enumerate() {
                assert_eq!(
                    buf.line_str(i).unwrap(),
                    line.as_str(),
                    "{sample:?} line {i}"
                );
            }
            if text.is_empty() {
                assert_eq!(buf.lines()[0].backing(), crate::LineBacking::Owned);
            } else {
                assert!(
                    buf.lines()
                        .iter()
                        .all(|line| line.backing() == crate::LineBacking::Shared),
                    "from_text should share one buffer, not a string per line: {sample:?}"
                );
                assert!(
                    buf.lines()
                        .iter()
                        .all(|line| line.text_points_into_shared())
                );
                if buf.line_count() > 1 {
                    assert!(buf.lines()[0].shares_allocation_with(&buf.lines()[1]));
                }
            }
        }
    }

    fn temp_file(label: &str) -> std::path::PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("rvim_mmap_{label}_{}_{n}.txt", std::process::id()))
    }

    fn assert_shared_read(buf: &Buffer, file_len: u64) {
        assert!(buf.mapped_file_len().is_none());
        assert!(
            buf.lines()
                .iter()
                .all(|line| line.backing() == crate::LineBacking::Shared),
            "a file at or under the floor is one shared read, not a map or a string per line"
        );
        assert!(
            buf.lines()
                .iter()
                .all(|line| line.text_points_into_shared())
        );
        assert_eq!(buf.lines()[0].shared_byte_len(), Some(file_len as usize));
    }

    #[cfg(target_os = "linux")]
    fn assert_not_in_maps(path: &std::path::Path) {
        let maps = fs::read_to_string("/proc/self/maps").unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            !maps.contains(name),
            "file {name} at or under the floor was mapped"
        );
    }

    #[test]
    fn small_file_is_read_once_and_edit_copies_only_that_line() {
        let path = temp_file("edit");
        fs::write(&path, b"alpha\nbeta\ngamma\n").unwrap();
        let file_len = fs::metadata(&path).unwrap().len();
        assert!(file_len <= MMAP_SIZE_FLOOR);
        let mut buf = Buffer::open(1, &path).unwrap();
        assert_shared_read(&buf, file_len);
        assert!(buf.lines()[0].shares_allocation_with(&buf.lines()[2]));
        assert_eq!(buf.line_str(0).unwrap(), "alpha");
        assert_eq!(buf.line_str(1).unwrap(), "beta");
        assert!(buf.has_final_newline());
        #[cfg(target_os = "linux")]
        assert_not_in_maps(&path);

        buf.set_line_text(1, "BETA".to_string()).unwrap();
        assert_eq!(buf.line_str(1).unwrap(), "BETA");
        assert_eq!(buf.lines()[1].backing(), crate::LineBacking::Owned);
        assert_eq!(buf.lines()[0].backing(), crate::LineBacking::Shared);
        assert_eq!(buf.lines()[2].backing(), crate::LineBacking::Shared);
        assert!(buf.lines()[0].shares_allocation_with(&buf.lines()[2]));
        assert!(buf.lines()[0].text_points_into_shared());
        assert!(!buf.lines()[1].text_points_into_shared());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn dos_mac_and_bom_files_share_one_read() {
        let dos = temp_file("dos");
        fs::write(&dos, b"one\r\ntwo\r\n").unwrap();
        let buf = Buffer::open(1, &dos).unwrap();
        assert_eq!(buf.fileformat(), FileFormat::Dos);
        assert_eq!(buf.line_str(0).unwrap(), "one");
        assert_eq!(buf.line_str(1).unwrap(), "two");
        assert!(buf.has_final_newline());
        assert_shared_read(&buf, fs::metadata(&dos).unwrap().len());
        let _ = fs::remove_file(&dos);

        let mac = temp_file("mac");
        fs::write(&mac, b"one\rtwo\r").unwrap();
        let buf = Buffer::open(2, &mac).unwrap();
        assert_eq!(buf.fileformat(), FileFormat::Mac);
        assert_eq!(buf.line_str(0).unwrap(), "one");
        assert_eq!(buf.line_str(1).unwrap(), "two");
        assert!(buf.has_final_newline());
        assert_shared_read(&buf, fs::metadata(&mac).unwrap().len());
        let _ = fs::remove_file(&mac);

        let bom = temp_file("bom");
        fs::write(&bom, b"\xEF\xBB\xBFalpha\nbeta").unwrap();
        let buf = Buffer::open(3, &bom).unwrap();
        assert!(buf.is_bomb());
        assert!(!buf.has_final_newline());
        assert_eq!(buf.line_str(0).unwrap(), "alpha");
        assert_eq!(buf.line_str(1).unwrap(), "beta");
        assert_eq!(buf.lines()[0].backing(), crate::LineBacking::Shared);
        assert!(buf.mapped_file_len().is_none());
        let _ = fs::remove_file(&bom);
    }

    #[test]
    fn many_short_lines_and_a_long_line_share_one_read() {
        let many = temp_file("many");
        {
            let mut out = std::io::BufWriter::new(File::create(&many).unwrap());
            for i in 0..20_000u32 {
                writeln!(out, "s{i:05}").unwrap();
            }
        }
        let buf = Buffer::open(1, &many).unwrap();
        assert_eq!(buf.line_count(), 20_000);
        assert_eq!(buf.line_str(0).unwrap(), "s00000");
        assert_eq!(buf.line_str(19_999).unwrap(), "s19999");
        let file_len = fs::metadata(&many).unwrap().len();
        assert!(file_len <= MMAP_SIZE_FLOOR);
        assert_shared_read(&buf, file_len);
        assert!(buf.lines()[0].shares_allocation_with(&buf.lines()[19_999]));
        let _ = fs::remove_file(&many);

        let long = temp_file("long");
        let mut body = vec![b'x'; 256 * 1024];
        body.extend_from_slice(b"END\n");
        fs::write(&long, &body).unwrap();
        let buf = Buffer::open(1, &long).unwrap();
        assert_eq!(buf.line_count(), 1);
        assert_shared_read(&buf, fs::metadata(&long).unwrap().len());
        assert!(buf.line_str(0).unwrap().ends_with("xxxEND"));
        assert_eq!(buf.line_str(0).unwrap().len(), body.len() - 1);
        let _ = fs::remove_file(&long);
    }

    fn write_sized(path: &std::path::Path, len: u64) {
        let mut out = std::io::BufWriter::new(File::create(path).unwrap());
        let chunk = [b'x'; 1024 * 1024];
        let mut left = len;
        while left > 0 {
            let take = std::cmp::min(left, chunk.len() as u64) as usize;
            out.write_all(&chunk[..take]).unwrap();
            left -= take as u64;
        }
        out.flush().unwrap();
    }

    #[test]
    fn file_at_the_size_floor_is_read_and_just_above_is_mapped() {
        let at = temp_file("floor");
        write_sized(&at, MMAP_SIZE_FLOOR);
        let buf = Buffer::open(1, &at).unwrap();
        assert_eq!(fs::metadata(&at).unwrap().len(), MMAP_SIZE_FLOOR);
        assert_shared_read(&buf, MMAP_SIZE_FLOOR);
        assert_eq!(buf.line_count(), 1);
        assert_eq!(buf.line_str(0).unwrap().len(), MMAP_SIZE_FLOOR as usize);
        #[cfg(target_os = "linux")]
        assert_not_in_maps(&at);
        drop(buf);
        let _ = fs::remove_file(&at);

        let above = temp_file("above");
        let above_len = MMAP_SIZE_FLOOR + 1;
        write_sized(&above, above_len);
        let buf = Buffer::open(2, &above).unwrap();
        assert_eq!(buf.mapped_file_len(), Some(above_len as usize));
        assert!(
            buf.lines()
                .iter()
                .all(|line| line.backing() == crate::LineBacking::Mmap)
        );
        // The line still indexes the map, but `as_str` is a private snapshot.
        assert!(!buf.lines()[0].text_points_into_shared());
        assert_eq!(buf.line_str(0).unwrap().len(), above_len as usize);
        assert!(buf.line_str(0).unwrap().bytes().all(|b| b == b'x'));
        #[cfg(target_os = "linux")]
        {
            let maps = fs::read_to_string("/proc/self/maps").unwrap();
            let name = above.file_name().unwrap().to_str().unwrap();
            assert!(maps.contains(name), "file above the floor was not mapped");
        }
        drop(buf);
        let _ = fs::remove_file(&above);
    }

    #[test]
    fn read_logical_lines_splits_mac_and_dos_the_way_open_does() {
        let mac = temp_file("macread");
        fs::write(&mac, b"one\rtwo\r").unwrap();
        assert_eq!(
            read_logical_lines(&mac, "").unwrap().unwrap(),
            vec!["one".to_string(), "two".to_string()]
        );
        let dos = temp_file("dosread");
        fs::write(&dos, b"one\r\ntwo\r\n").unwrap();
        assert_eq!(
            read_logical_lines(&dos, "").unwrap().unwrap(),
            vec!["one".to_string(), "two".to_string()]
        );
        let empty = temp_file("emptyread");
        fs::write(&empty, b"").unwrap();
        assert_eq!(
            read_logical_lines(&empty, "").unwrap().unwrap(),
            Vec::<String>::new()
        );
        // :read strips a leading UTF-8 BOM from the inserted text, the same
        // way a buffer load does, and does not add a line for it.
        let bom = temp_file("bomread");
        fs::write(&bom, b"\xEF\xBB\xBFalpha\nbeta\n").unwrap();
        assert_eq!(
            read_logical_lines(&bom, "").unwrap().unwrap(),
            vec!["alpha".to_string(), "beta".to_string()]
        );
        let _ = fs::remove_file(&bom);
        let _ = fs::remove_file(&mac);
        let _ = fs::remove_file(&dos);
        let _ = fs::remove_file(&empty);
    }

    #[test]
    fn encrypted_file_is_not_mapped_but_lines_share_one_buffer() {
        let path = temp_file("crypt");
        let sealed = crypt::encrypt(b"alpha\nbeta\n", "secret", CryptMethod::Blowfish2);
        fs::write(&path, sealed).unwrap();
        let (buf, method) = Buffer::open_crypt(1, &path, "secret").unwrap();
        assert_eq!(method, Some(CryptMethod::Blowfish2));
        assert_eq!(buf.line_str(0).unwrap(), "alpha");
        assert_eq!(buf.line_str(1).unwrap(), "beta");
        assert!(buf.mapped_file_len().is_none());
        assert!(
            buf.lines()
                .iter()
                .all(|line| line.backing() == crate::LineBacking::Shared)
        );
        assert!(buf.lines()[0].shares_allocation_with(&buf.lines()[1]));
        assert!(buf.lines()[0].text_points_into_shared());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn invalid_utf8_is_rejected_and_directory_is_an_error() {
        let path = temp_file("badutf");
        fs::write(&path, b"ok\n\xff\n").unwrap();
        let err = Buffer::open(1, &path).unwrap_err();
        assert_eq!(err.code, "E474");
        let _ = fs::remove_file(&path);

        // Unix: open succeeds and the directory metadata is rejected.
        // Windows: open fails with NotFound, and the path is still a directory.
        let err = Buffer::open(1, &std::env::temp_dir()).unwrap_err();
        assert_eq!(err.code, "E484");

        let missing = temp_file("missing");
        let _ = fs::remove_file(&missing);
        let buf = Buffer::open(1, &missing).unwrap();
        assert!(buf.is_empty_buffer());
        assert_eq!(buf.name.as_deref(), Some(missing.as_path()));
    }

    #[test]
    fn empty_regular_file_is_not_mapped() {
        let path = temp_file("empty");
        fs::write(&path, b"").unwrap();
        let buf = Buffer::open(1, &path).unwrap();
        assert!(buf.is_empty_buffer());
        assert!(buf.mapped_file_len().is_none());
        assert_eq!(buf.line_count(), 1);
        assert_eq!(buf.line_str(0).unwrap(), "");
        let _ = fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn non_regular_files_use_the_read_fallback() {
        let buf = Buffer::open(1, Path::new("/dev/null")).unwrap();
        assert!(buf.is_empty_buffer());
        assert!(buf.mapped_file_len().is_none());

        let proc_path = Path::new("/proc/self/comm");
        if proc_path.is_file() {
            let buf = Buffer::open(1, proc_path).unwrap();
            assert!(
                buf.mapped_file_len().is_none(),
                "procfs files report size 0 and must be read, not mapped"
            );
            assert!(!buf.line_str(0).unwrap().is_empty());
        }

        let fifo = temp_file("fifo");
        let _ = fs::remove_file(&fifo);
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        let fifo_for_writer = fifo.clone();
        let writer = std::thread::spawn(move || {
            fs::write(&fifo_for_writer, b"fifo-line\n").unwrap();
        });
        let buf = Buffer::open(1, &fifo).unwrap();
        writer.join().unwrap();
        assert_eq!(buf.line_str(0).unwrap(), "fifo-line");
        assert_eq!(buf.lines()[0].backing(), crate::LineBacking::Shared);
        assert!(buf.lines()[0].text_points_into_shared());
        assert!(buf.mapped_file_len().is_none());
        let _ = fs::remove_file(&fifo);
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_mode_symlink_and_hard_link() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let target = temp_file("mode");
        fs::write(&target, b"old\n").unwrap();
        let mut perms = fs::metadata(&target).unwrap().permissions();
        perms.set_mode(0o600);
        fs::set_permissions(&target, perms).unwrap();

        let link = temp_file("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut buf = Buffer::from_text(1, "via-link");
        buf.save(&link, false).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&target).unwrap(), b"via-link\n");
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);

        // chown clears setuid/setgid, so the mode has to be applied after it.
        let special = temp_file("setuid");
        fs::write(&special, b"old\n").unwrap();
        let mut bits = fs::metadata(&special).unwrap().permissions();
        bits.set_mode(0o4755);
        fs::set_permissions(&special, bits).unwrap();
        let mut special_buf = Buffer::from_text(2, "kept-bits");
        special_buf.save(&special, false).unwrap();
        assert_eq!(fs::metadata(&special).unwrap().mode() & 0o7777, 0o4755);
        let _ = fs::remove_file(&special);

        let linked = temp_file("hard");
        fs::hard_link(&target, &linked).unwrap();
        let inode = fs::metadata(&target).unwrap().ino();
        buf.set_line_text(0, "via-link-2".to_string()).unwrap();
        buf.save(&target, false).unwrap();
        assert_eq!(fs::read(&linked).unwrap(), b"via-link-2\n");
        assert_eq!(fs::metadata(&target).unwrap().ino(), inode);
        assert_eq!(fs::metadata(&linked).unwrap().ino(), inode);
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);

        let _ = fs::remove_file(&link);
        let _ = fs::remove_file(&linked);
        let _ = fs::remove_file(&target);
    }

    #[cfg(unix)]
    #[test]
    fn mapped_text_stays_valid_utf8_after_a_same_length_rewrite() {
        let path = temp_file("rewrite");
        let len = MMAP_SIZE_FLOOR + 1;
        write_sized(&path, len);
        let buf = Buffer::open(1, &path).unwrap();
        assert_eq!(buf.lines()[0].backing(), crate::LineBacking::Mmap);
        assert!(!buf.lines()[0].text_points_into_shared());
        let before = buf.line_str(0).unwrap();
        assert_eq!(before.len(), len as usize);
        assert!(before.bytes().all(|byte| byte == b'x'));

        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all(&vec![0xFF; len as usize]).unwrap();
        drop(file);
        let after = buf.line_str(0).unwrap();
        assert!(after.bytes().all(|byte| byte == b'x'));
        assert_eq!(after.len(), len as usize);
        let _ = fs::remove_file(&path);
    }
}
