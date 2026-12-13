//! :vimgrep / :lvimgrep populate the quickfix and location lists.

use rvim_app::Session;

#[test]
fn vimgrep_fills_the_quickfix_list_and_lvimgrep_the_location_list() {
    let dir = std::env::temp_dir().join("rvim_m6_vimgrep");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    std::fs::write(&a, "one foo\ntwo\nfoo again\n").unwrap();
    std::fs::write(&b, "nothing\nfoo here\n").unwrap();
    let mut s = Session::new();
    s.ex(&format!("vimgrep /foo/j {}", dir.join("*.txt").display()))
        .unwrap();
    let history = s.editor.messages.history().join("\n");
    assert!(history.contains("3 matches in 2 files"), "{history}");
    // Read the list length through a variable rather than a scratch file: the
    // old version wrote to a hard-coded absolute path that only exists on the
    // developer's machine.
    s.ex("let g:qf_count = len(getqflist())").unwrap();
    assert_eq!(
        s.viml
            .env
            .get_var("g:qf_count")
            .expect("g:qf_count")
            .to_number(),
        3
    );
    s.ex(&format!("lvimgrep /again/ {}", a.display())).unwrap();
    let history = s.editor.messages.history().join("\n");
    assert!(history.contains("1 match in 1 file"), "{history}");
    s.ex("let g:loc_count = len(getloclist(0))").unwrap();
    assert_eq!(
        s.viml
            .env
            .get_var("g:loc_count")
            .expect("g:loc_count")
            .to_number(),
        1
    );
    let _ = std::fs::remove_dir_all(dir);
}
