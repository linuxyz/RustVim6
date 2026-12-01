//! Linux TUI coverage for the file open path.
//!
//! These tests go through [`Session::open_file`] and [`Tui`] — the same open
//! and grid path the non-`--gui` binary uses. Files at or under
//! [`MMAP_SIZE_FLOOR`] are one shared read. A file above that floor is mapped.
//! Painting, scrolling, and a one-line edit are checked on both paths.
//!
//! Fixture sizes (also printed when the test runs):
//! - `SHORT_LINE_COUNT` lines of `sNNNNNN` (under the floor)
//! - one line of about `LONG_LINE_BYTES` ASCII bytes (under the floor)
//! - one file of `LARGE_FILE_BYTES` (1 KiB records, above the floor)

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use rvim_app::Session;
use rvim_app::tui::Tui;
use rvim_buffer::{Buffer, LineBacking, MMAP_SIZE_FLOOR};
use rvim_term::ScriptedKeys;

const SHORT_LINE_COUNT: usize = 200_000;
const LONG_LINE_BYTES: usize = 8 * 1024 * 1024;
const LARGE_FILE_BYTES: usize = 256 * 1024 * 1024;
const LARGE_RECORD: usize = 1024;

struct ThreadAlloc {
    bytes: Cell<usize>,
    busy: Cell<bool>,
}

thread_local! {
    static THREAD_ALLOC: ThreadAlloc = const {
        ThreadAlloc {
            bytes: Cell::new(0),
            busy: Cell::new(false),
        }
    };
}

struct CountAlloc;

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            // Count only this thread. `cargo test` runs the fixtures in
            // parallel, and a process-wide counter mixed their allocations.
            let _ = THREAD_ALLOC.try_with(|slot| {
                if slot.busy.replace(true) {
                    return;
                }
                slot.bytes
                    .set(slot.bytes.get().saturating_add(layout.size()));
                slot.busy.set(false);
            });
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

#[global_allocator]
static GLOBAL: CountAlloc = CountAlloc;

fn allocated() -> usize {
    THREAD_ALLOC.with(|slot| slot.bytes.get())
}

struct Tmp(PathBuf);

impl Tmp {
    fn new(label: &str) -> Self {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "rvim_tui_mmap_{label}_{}_{n}.txt",
            std::process::id()
        ));
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn screen(tui: &mut Tui, notation: &str, cols: usize, rows: usize) -> Vec<String> {
    let mut keys = ScriptedKeys::from_notation(notation);
    let mut sink = Vec::new();
    tui.run(&mut keys, &mut sink, cols, rows).unwrap();
    tui.screen_text(cols, rows)
        .split('\n')
        .map(str::to_string)
        .collect()
}

fn open_measured(path: &Path) -> (Session, usize) {
    let mut session = Session::new();
    let before = allocated();
    session.open_file(path).expect("TUI session opens the file");
    let delta = allocated().saturating_sub(before);
    (session, delta)
}

fn assert_linux_not_mapped(path: &Path) {
    #[cfg(target_os = "linux")]
    {
        let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
        let name = path.file_name().and_then(|n| n.to_str()).unwrap();
        assert!(
            !maps.contains(name),
            "file {name} at or under {MMAP_SIZE_FLOOR} bytes was mapped"
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
    }
}

fn assert_shared_read(buf: &Buffer, file_len: u64) {
    assert!(file_len <= MMAP_SIZE_FLOOR);
    assert!(buf.mapped_file_len().is_none());
    assert!(
        buf.lines()
            .iter()
            .all(|line| line.backing() == LineBacking::Shared),
        "every line should be a range in the single read, not a map or an owned string"
    );
    let check = [0, buf.line_count() / 2, buf.line_count() - 1];
    for idx in check {
        let line = &buf.lines()[idx];
        assert!(
            line.text_points_into_shared(),
            "line {idx} text is not a pointer into the shared read"
        );
        assert_eq!(line.shared_byte_len(), Some(file_len as usize));
    }
    if buf.line_count() > 1 {
        assert!(buf.lines()[0].shares_allocation_with(&buf.lines()[buf.line_count() - 1]));
    }
}

fn assert_linux_map(path: &Path) {
    #[cfg(target_os = "linux")]
    {
        let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
        let name = path.file_name().and_then(|n| n.to_str()).unwrap();
        assert!(
            maps.contains(name),
            "file {name} was not mapped (/proc/self/maps has no entry)"
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
    }
}

fn assert_mapped_view(buf: &Buffer, file_len: u64) {
    assert_eq!(buf.mapped_file_len(), Some(file_len as usize));
    assert!(
        buf.lines()
            .iter()
            .all(|line| line.backing() == LineBacking::Mmap),
        "every line should be a range in the map, not an owned string"
    );
    let check = [0, buf.line_count() / 2, buf.line_count() - 1];
    for idx in check {
        let line = &buf.lines()[idx];
        assert!(
            !line.text_points_into_shared(),
            "line {idx} &str must be a private snapshot, not a pointer into the file map"
        );
    }
    if buf.line_count() > 1 {
        assert!(buf.lines()[0].shares_allocation_with(&buf.lines()[buf.line_count() - 1]));
    }
}

fn heavy_fixtures() -> bool {
    std::env::var_os("RVIM_MMAP_HEAVY").is_some()
}

#[test]
fn tui_opens_many_short_lines_scrolls_and_edits_one() {
    if !heavy_fixtures() {
        eprintln!("skipping 200k-line fixture; set RVIM_MMAP_HEAVY=1 to run it");
        return;
    }
    let tmp = Tmp::new("short");
    {
        let mut out = BufWriter::with_capacity(1 << 20, File::create(tmp.path()).unwrap());
        for i in 0..SHORT_LINE_COUNT {
            writeln!(out, "s{i:06}").unwrap();
        }
        out.flush().unwrap();
    }
    let file_len = std::fs::metadata(tmp.path()).unwrap().len();
    let (session, delta) = open_measured(tmp.path());
    assert_shared_read(session.editor.current_buffer(), file_len);
    assert_linux_not_mapped(tmp.path());
    let index_bytes = std::mem::size_of::<rvim_buffer::Line>() * SHORT_LINE_COUNT;
    eprintln!(
        "read short: lines={SHORT_LINE_COUNT} file_bytes={file_len} \
         line_struct_bytes={index_bytes} alloc_during_open={delta}"
    );

    let mut tui = Tui::new(session);
    let rows = screen(&mut tui, "", 40, 12);
    assert_eq!(rows[0], "s000000", "first screen row: {rows:?}");
    let rows = screen(&mut tui, "<PageDown>", 40, 12);
    assert_ne!(
        rows[0], "s000000",
        "page down should move the viewport: {rows:?}"
    );
    assert!(tui.session.editor.cursor().line > 0);
    let rows = screen(&mut tui, "G", 40, 12);
    assert!(
        rows.iter().any(|row| row.contains("s199999")),
        "jump to the end should show the last line: {rows:?}"
    );

    let rows = screen(&mut tui, "ggiZ<Esc>", 40, 12);
    assert!(
        rows[0].starts_with("Zs000000"),
        "edit should show on the first row: {rows:?}"
    );
    let buf = tui.session.editor.current_buffer();
    assert_eq!(buf.lines()[0].backing(), LineBacking::Owned);
    assert_eq!(buf.line_str(0).unwrap(), "Zs000000");
    assert_eq!(buf.lines()[1].backing(), LineBacking::Shared);
    assert!(buf.lines()[1].text_points_into_shared());
    assert_eq!(buf.line_str(1).unwrap(), "s000001");
    assert!(buf.lines()[1].shares_allocation_with(&buf.lines()[SHORT_LINE_COUNT - 1]));
    assert_eq!(
        buf.lines()[SHORT_LINE_COUNT - 1].backing(),
        LineBacking::Shared
    );
    assert!(buf.mapped_file_len().is_none());
}

#[test]
fn tui_opens_a_very_long_line_and_scrolls_to_its_end() {
    let tmp = Tmp::new("long");
    {
        let mut out = BufWriter::with_capacity(1 << 20, File::create(tmp.path()).unwrap());
        out.write_all(b"START-").unwrap();
        let chunk = [b'y'; 64 * 1024];
        let mut left = LONG_LINE_BYTES;
        while left > 0 {
            let take = left.min(chunk.len());
            out.write_all(&chunk[..take]).unwrap();
            left -= take;
        }
        out.write_all(b"-END\n").unwrap();
        out.flush().unwrap();
    }
    let file_len = std::fs::metadata(tmp.path()).unwrap().len();
    let (session, delta) = open_measured(tmp.path());
    {
        let buf = session.editor.current_buffer();
        assert_eq!(buf.line_count(), 1);
        assert_shared_read(buf, file_len);
        let text = buf.line_str(0).unwrap();
        assert!(text.starts_with("START-"));
        assert!(text.ends_with("-END"));
        assert_eq!(text.len(), file_len as usize - 1);
        assert!(buf.lines()[0].text_points_into_shared());
    }
    assert_linux_not_mapped(tmp.path());
    eprintln!(
        "read long: file_bytes={file_len} line_bytes={} alloc_during_open={delta}",
        file_len - 1
    );
    // One read of the file, plus a small line index. A second full copy of
    // the bytes would push the total past `file_len + file_len / 2`.
    let file_len = file_len as usize;
    assert!(
        delta >= file_len,
        "the single read should allocate the file once, got {delta}"
    );
    assert!(
        delta < file_len + file_len / 2,
        "opening the long line allocated {delta} bytes"
    );

    let mut tui = Tui::new(session);
    let rows = screen(&mut tui, "", 48, 8);
    assert!(
        rows[0].starts_with("START-"),
        "long line should show its start: {:?}",
        rows[0]
    );
    let rows = screen(&mut tui, "$", 48, 8);
    assert!(
        rows[0].ends_with("-END"),
        "horizontal scroll should show the end of the line: {:?}",
        rows[0]
    );
    assert!(rows[0].chars().count() <= 48);

    let rows = screen(&mut tui, "0iQ<Esc>", 48, 8);
    assert!(
        rows[0].starts_with("QSTART-"),
        "insert at column 0: {:?}",
        rows[0]
    );
    let buf = tui.session.editor.current_buffer();
    assert_eq!(buf.lines()[0].backing(), LineBacking::Owned);
    assert!(buf.line_str(0).unwrap().starts_with("QSTART-"));
    assert!(buf.line_str(0).unwrap().ends_with("-END"));
    assert!(buf.mapped_file_len().is_none());
}

#[test]
fn tui_opens_a_large_file_scrolls_and_copy_on_write_edits() {
    if !heavy_fixtures() {
        eprintln!("skipping 256 MiB fixture; set RVIM_MMAP_HEAVY=1 to run it");
        return;
    }
    let tmp = Tmp::new("large");
    write_large(tmp.path());
    let file_len = std::fs::metadata(tmp.path()).unwrap().len();
    assert_eq!(file_len, LARGE_FILE_BYTES as u64);
    assert!(file_len > MMAP_SIZE_FLOOR);

    let (session, delta) = open_measured(tmp.path());
    let lines = session.editor.current_buffer().line_count();
    let index_bytes = std::mem::size_of::<rvim_buffer::Line>() * lines;
    assert_mapped_view(session.editor.current_buffer(), file_len);
    assert_linux_map(tmp.path());
    eprintln!(
        "mmap large: file_bytes={file_len} lines={lines} line_struct_bytes={index_bytes} \
         alloc_during_open={delta}"
    );
    assert!(
        delta < LARGE_FILE_BYTES / 2,
        "open allocated {delta} bytes for a {LARGE_FILE_BYTES}-byte file \
         (line index is {index_bytes} bytes); a whole-file copy would exceed half the file"
    );

    let mut tui = Tui::new(session);
    let rows = screen(&mut tui, "", 60, 14);
    assert!(
        rows[0].starts_with("FIRST-LINE-OF-LARGE-FILE"),
        "first row: {:?}",
        rows[0]
    );
    let rows = screen(&mut tui, "<PageDown>", 60, 14);
    assert!(
        !rows[0].starts_with("FIRST-LINE-OF-LARGE-FILE"),
        "page down should leave the first line: {:?}",
        rows[0]
    );
    assert!(tui.session.editor.cursor().line > 0);
    let rows = screen(&mut tui, "G", 60, 14);
    assert!(
        rows.iter()
            .any(|row| row.contains("LAST-LINE-OF-LARGE-FILE")),
        "end of the large file should be on screen: {rows:?}"
    );

    let rows = screen(&mut tui, "ggiZ<Esc>", 60, 14);
    assert!(
        rows[0].starts_with("ZFIRST-LINE-OF-LARGE-FILE"),
        "edited first line: {:?}",
        rows[0]
    );
    let buf = tui.session.editor.current_buffer();
    assert_eq!(buf.lines()[0].backing(), LineBacking::Owned);
    assert!(
        buf.line_str(0)
            .unwrap()
            .starts_with("ZFIRST-LINE-OF-LARGE-FILE")
    );
    assert!(!buf.lines()[0].text_points_into_shared());
    assert_eq!(buf.lines()[1].backing(), LineBacking::Mmap);
    assert!(!buf.lines()[1].text_points_into_shared());
    assert_eq!(buf.line_str(1).unwrap().len(), LARGE_RECORD - 1);
    assert!(buf.lines()[1].shares_allocation_with(&buf.lines()[lines - 1]));
    assert_eq!(buf.lines()[lines - 1].backing(), LineBacking::Mmap);
    assert!(
        buf.line_str(lines - 1)
            .unwrap()
            .starts_with("LAST-LINE-OF-LARGE-FILE")
    );
    assert_eq!(buf.mapped_file_len(), Some(LARGE_FILE_BYTES));
}

fn write_large(path: &Path) {
    let records = LARGE_FILE_BYTES / LARGE_RECORD;
    let mut out = BufWriter::with_capacity(1 << 20, File::create(path).unwrap());
    let mut record = vec![b'x'; LARGE_RECORD - 1];
    record[..b"FIRST-LINE-OF-LARGE-FILE".len()].copy_from_slice(b"FIRST-LINE-OF-LARGE-FILE");
    out.write_all(&record).unwrap();
    out.write_all(b"\n").unwrap();

    let middle = records - 2;
    let chunk_lines = 64;
    let mut chunk = Vec::with_capacity(LARGE_RECORD * chunk_lines);
    for _ in 0..chunk_lines {
        chunk.extend(std::iter::repeat_n(b'x', LARGE_RECORD - 1));
        chunk.push(b'\n');
    }
    let full = middle / chunk_lines;
    let rem = middle % chunk_lines;
    for _ in 0..full {
        out.write_all(&chunk).unwrap();
    }
    if rem > 0 {
        out.write_all(&chunk[..rem * LARGE_RECORD]).unwrap();
    }

    record.fill(b'x');
    record[..b"LAST-LINE-OF-LARGE-FILE".len()].copy_from_slice(b"LAST-LINE-OF-LARGE-FILE");
    out.write_all(&record).unwrap();
    out.write_all(b"\n").unwrap();
    out.flush().unwrap();
}
