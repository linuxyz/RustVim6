//! Saving a mapped buffer must not truncate the mapping it is still reading.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

use rvim_app::Session;
use rvim_app::tui::Tui;
use rvim_buffer::{Buffer, LineBacking, MMAP_SIZE_FLOOR};

fn path(label: &str) -> PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "rvim_mapped_save_{label}_{}_{n}.txt",
        std::process::id()
    ))
}

/// A file just over the mmap floor: line 0 is `HEAD`, the rest is padding.
fn write_mapped_fixture(path: &std::path::Path) {
    let mut out = BufWriter::new(File::create(path).unwrap());
    writeln!(out, "HEAD").unwrap();
    let mut left = MMAP_SIZE_FLOOR;
    let chunk = [b'x'; 1024 * 1024];
    while left > 0 {
        let take = std::cmp::min(left, chunk.len() as u64) as usize;
        out.write_all(&chunk[..take]).unwrap();
        left -= take as u64;
    }
    out.write_all(b"\n").unwrap();
    out.flush().unwrap();
}

#[test]
fn mapped_write_then_render_keeps_the_edit() {
    let path = path("plain");
    write_mapped_fixture(&path);
    let mut session = Session::new();
    session.open_file(&path).unwrap();
    assert_eq!(
        session.editor.current_buffer().lines()[0].backing(),
        LineBacking::Mmap
    );
    session
        .editor
        .set_line_text(0, "EDITED".to_string())
        .unwrap();
    session.ex("w").unwrap();
    assert_eq!(
        session.editor.current_buffer().line_str(0).unwrap(),
        "EDITED"
    );
    assert!(
        session
            .editor
            .current_buffer()
            .line_str(1)
            .unwrap()
            .starts_with('x')
    );
    assert_ne!(
        session.editor.current_buffer().lines()[1].backing(),
        LineBacking::Mmap,
        "the overwrite must drop the mapping of this inode"
    );
    let mut tui = Tui::new(session);
    let rows = {
        let grid = tui.grid(40, 8);
        grid.row_text(0)
    };
    assert!(
        rows.contains("EDITED"),
        "redraw after :w must show the edit, got {rows:?}"
    );
    let on_disk = std::fs::read(&path).unwrap();
    assert!(on_disk.starts_with(b"EDITED\n"));
    assert!(on_disk.windows(4).any(|w| w == b"xxxx"));
    let _ = std::fs::remove_file(&path);
    let _ = tui;
}

#[test]
fn mapped_save_crypt_then_read_does_not_use_the_old_mapping() {
    let path = path("crypt");
    write_mapped_fixture(&path);
    let mut buf = Buffer::open(1, &path).unwrap();
    assert_eq!(buf.lines()[0].backing(), LineBacking::Mmap);
    buf.set_line_text(0, "SECRET".to_string()).unwrap();
    buf.save_crypt(&path, false, "secret", rvim_buffer::crypt::CryptMethod::Zip)
        .unwrap();
    assert_eq!(buf.line_str(0).unwrap(), "SECRET");
    assert!(buf.line_str(1).unwrap().starts_with('x'));
    assert_ne!(buf.lines()[1].backing(), LineBacking::Mmap);
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes.starts_with(b"VimCrypt~01!"));
    let (reopened, method) = Buffer::open_crypt(2, &path, "secret").unwrap();
    assert_eq!(method, Some(rvim_buffer::crypt::CryptMethod::Zip));
    assert_eq!(reopened.line_str(0).unwrap(), "SECRET");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn mapped_wq_and_x_write_the_edit_and_quit() {
    for command in ["wq", "x"] {
        let path = path(command);
        write_mapped_fixture(&path);
        let mut session = Session::new();
        session.open_file(&path).unwrap();
        session
            .editor
            .set_line_text(0, format!("VIA-{command}"))
            .unwrap();
        let outcome = session.ex(command).unwrap();
        assert!(
            matches!(outcome, rvim_ex::ExOutcome::Quit { exit_code: 0, .. }),
            "{command} should quit"
        );
        let bytes = std::fs::read(&path).unwrap();
        let head = format!("VIA-{command}\n");
        assert!(
            bytes.starts_with(head.as_bytes()),
            "{command} left {:?}",
            String::from_utf8_lossy(&bytes[..head.len().min(bytes.len())])
        );
        let _ = std::fs::remove_file(&path);
    }
}

#[test]
fn truncating_a_mapped_file_is_reported_instead_of_crashing() {
    let path = path("trunc");
    write_mapped_fixture(&path);
    let mut session = Session::new();
    session.open_file(&path).unwrap();
    session.editor.set_line_text(0, "KEEP".to_string()).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(8).unwrap();
    drop(file);
    let mut tui = Tui::new(session);
    let row = tui.grid(40, 8).row_text(0);
    let history = tui.session.message_history().join("\n");
    assert!(
        history.contains("truncated"),
        "expected a truncation warning, got {history:?} row={row:?}"
    );
    assert_eq!(
        tui.session.editor.current_buffer().line_str(0).unwrap(),
        "KEEP"
    );
    assert_eq!(tui.session.editor.current_buffer().line_str(1).unwrap(), "");
    let err = tui.session.ex("w");
    assert!(
        err.is_err(),
        "saving after a truncated mapping must be refused"
    );
    let _ = std::fs::remove_file(&path);
}
