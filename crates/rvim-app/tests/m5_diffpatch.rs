//! :diffpatch applies an external patch and shows the result in a diff split.

use rvim_app::Session;

/// True when the ambient `patch` can apply a trivial patch through the same
/// relative-name invocation `:diffpatch` uses.
///
/// The `patch` on the Windows CI runner is an MSYS build that is on PATH but
/// does not accept absolute drive-letter arguments, so a `--version` probe is
/// not representative.
fn patch_tool_can_apply() -> bool {
    let dir = std::env::temp_dir().join(format!("rvim_m5_patchprobe_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let ok = std::fs::write(dir.join("original.txt"), "one\ntwo\n").is_ok()
        && std::fs::write(
            dir.join("change.patch"),
            "--- a.txt\n+++ a.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n",
        )
        .is_ok()
        && std::process::Command::new("patch")
            .current_dir(&dir)
            .args(["-p0", "-i", "change.patch", "original.txt"])
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
    let applied = ok
        && std::fs::read_to_string(dir.join("original.txt"))
            .map(|text| text.contains("TWO"))
            .unwrap_or(false);
    let _ = std::fs::remove_dir_all(&dir);
    applied
}

#[test]
fn diffpatch_opens_the_patched_copy_in_diff_mode() {
    if !patch_tool_can_apply() {
        eprintln!("skipped: the external patch tool cannot apply a trivial patch");
        return;
    }
    let dir = std::env::temp_dir().join("rvim_m5_diffpatch");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo\n").unwrap();
    let patch = dir.join("change.patch");
    std::fs::write(
        &patch,
        "--- a.txt\n+++ a.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n",
    )
    .unwrap();
    let mut s = Session::new();
    s.open_file(&file).unwrap();
    s.ex("set fileformat=unix").unwrap();
    s.ex(&format!("diffpatch {}", patch.display())).unwrap();
    let text = s.editor.current_buffer().full_text();
    assert!(text.contains("TWO"), "patched buffer: {text}");
    assert!(s.editor.windows.ids().len() >= 2, "a split was created");
    assert!(s.editor.in_diff_mode(s.editor.current_win_id()));
    let _ = std::fs::remove_dir_all(dir);
}
