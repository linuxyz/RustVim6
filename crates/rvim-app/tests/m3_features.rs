//! M3 tests: VimL expressions, statements, functions, exceptions and sourcing
//! the real runtime scripts (`defaults.vim`, `filetype.vim`).

use rvim_app::Session;
use rvim_viml::Value;

fn session() -> Session {
    Session::new()
}

fn msg(s: &Session) -> String {
    s.message_history().join("\n")
}

fn global(s: &Session, name: &str) -> Option<Value> {
    s.viml.env.globals.get(name).cloned()
}

fn global_string(s: &Session, name: &str) -> String {
    global(s, name)
        .unwrap_or_else(|| panic!("missing g:{name}"))
        .to_string_value()
}

fn number(s: &Session, name: &str) -> i64 {
    global(s, name)
        .unwrap_or_else(|| panic!("missing g:{name}"))
        .to_number()
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rvim_m3_{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Path of a vendored runtime script, or `None` when the baseline checkout is
/// absent (it is not versioned: run `scripts/fetch-reference.ps1`).
fn runtime_script(name: &str) -> Option<std::path::PathBuf> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../reference/vim/runtime")
        .join(name);
    if !path.is_file() {
        eprintln!(
            "skipping runtime test: {} missing (run scripts/fetch-reference.ps1)",
            path.display()
        );
        return None;
    }
    Some(path)
}

// ------------------------------------------------------------- expressions

#[test]
fn echo_evaluates_expressions() {
    let mut s = session();
    s.ex("let x = 21").unwrap();
    s.ex("echo x * 2").unwrap();
    s.ex("echo 'a' . 'b' . x").unwrap();
    s.ex("echo [1, 2, 3][1]").unwrap();
    s.ex("echo {'k': 'v'}.k").unwrap();
    assert_eq!(msg(&s), "42\nab21\n2\nv");
}

#[test]
fn string_and_number_coercions_follow_vim() {
    let mut s = session();
    s.ex("echo 10 / 3").unwrap();
    s.ex("echo 10 / 3.0").unwrap();
    s.ex("echo '12abc' + 3").unwrap();
    s.ex("echo '5' > 4").unwrap();
    assert_eq!(msg(&s), "3\n3.333333\n15\n1"); // vim '%g' (6 significant digits)
}

#[test]
fn comparison_and_regex_operators() {
    let mut s = session();
    s.ex("echo 'Evim' =~? 'evim'").unwrap();
    s.ex("echo 'Evim' =~# 'evim'").unwrap();
    s.ex("echo 'xterm-256color' =~ '^xterm'").unwrap();
    s.ex("echo 'abc' !~ 'z'").unwrap();
    s.ex("echo 2 == 2 && 3 != 4").unwrap();
    assert_eq!(msg(&s), "1\n0\n1\n1\n1");
}

// ------------------------------------------------------------------ :let

#[test]
fn let_scopes_and_operators() {
    let mut s = session();
    s.ex("let g:foo = 1").unwrap();
    s.ex("let foo += 9").unwrap();
    s.ex("let list = [1, 2]").unwrap();
    s.ex("let list += [3]").unwrap();
    s.ex("let str = 'ab' . 'cd'").unwrap();
    s.ex("echo g:foo foo str list").unwrap();
    // Undefined global becomes a script/global variable; b:/g: prefixes work.
    assert_eq!(msg(&s), "10 10 abcd [1, 2, 3]");
}

#[test]
fn legacy_unscoped_names_follow_vim_scope_rules() {
    let dir = temp_dir("legacy_scope");
    let path = dir.join("scope.vim");
    std::fs::write(
        &path,
        "let s:only_script = 'script'\n\
         let g:top_has_script = exists('only_script')\n\
         let g:only = 'global'\n\
         let g:top_value = only\n\
         function! ReadUnscoped()\n\
           return only\n\
         endfunction\n\
         function! ReadScript()\n\
           return s:only_script\n\
         endfunction\n\
         function! UnletLocal()\n\
           let only = 'local'\n\
           unlet only\n\
           return exists('l:only') . ',' . exists('g:only') . ',' . g:only\n\
         endfunction\n\
         function! UnletMissing()\n\
           unlet only\n\
         endfunction\n",
    )
    .unwrap();
    let mut s = session();
    s.source(&path).unwrap();
    assert_eq!(number(&s, "top_has_script"), 0);
    assert_eq!(global_string(&s, "top_value"), "global");
    let errors = s.report.error_count;
    let _ = s.ex("call ReadUnscoped()");
    assert!(s.report.error_count > errors);
    assert!(msg(&s).contains("E121"), "messages: {}", msg(&s));
    assert_eq!(global_string(&s, "only"), "global");
    s.ex("let g:script_value = ReadScript()").unwrap();
    assert_eq!(global_string(&s, "script_value"), "script");
    s.ex("let g:unlet_local = UnletLocal()").unwrap();
    assert_eq!(global_string(&s, "unlet_local"), "0,1,global");
    let errors = s.report.error_count;
    let _ = s.ex("call UnletMissing()");
    assert!(s.report.error_count > errors);
    assert!(msg(&s).contains("E108"), "messages: {}", msg(&s));
    assert_eq!(global_string(&s, "only"), "global");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scope_dictionary_alias_survives_later_global_writes() {
    let mut s = session();
    s.ex("let g:a = 1").unwrap();
    s.ex("let d = g:").unwrap();
    s.ex("let g:b = 2").unwrap();
    s.ex("let d.c = 3").unwrap();
    assert_eq!(number(&s, "a"), 1);
    assert_eq!(number(&s, "b"), 2);
    assert!(global(&s, "d").is_some());
    s.ex("let g:read_b = d.b").unwrap();
    s.ex("let g:read_c = d.c").unwrap();
    assert_eq!(number(&s, "read_b"), 2);
    assert_eq!(number(&s, "read_c"), 3);
}

#[test]
fn let_option_and_missing_variable_error() {
    let mut s = session();
    s.ex("let &tabstop = 4").unwrap();
    assert_eq!(s.editor.options.num_or("tabstop", 0), 4);
    assert_eq!(s.ex("let nope = undefined_var").unwrap_err().code, "E121");
}

#[test]
fn let_and_unlet_environment_variables() {
    let var = format!("RVIM_M3_ENV_LET_{}", std::process::id());
    let mut s = session();
    s.ex(&format!("let ${var} = 'assigned'")).unwrap();
    assert_eq!(std::env::var(&var).unwrap(), "assigned");
    s.ex(&format!("let g:env_readback = ${var}")).unwrap();
    assert_eq!(global_string(&s, "env_readback"), "assigned");
    s.ex(&format!("unlet ${var}")).unwrap();
    assert!(std::env::var(&var).is_err());
}

#[test]
fn legacy_v_errors_exists_and_can_be_reset() {
    let mut s = session();
    s.ex("let g:has_errors = exists('v:errors')").unwrap();
    s.ex("let g:errors_type = type(v:errors)").unwrap();
    s.ex("let v:errors = []").unwrap();
    assert_eq!(number(&s, "has_errors"), 1);
    assert_eq!(number(&s, "errors_type"), 3);
}

#[test]
fn let_container_elements_and_slices() {
    let mut s = session();
    s.ex("let d = {'a': 1}").unwrap();
    s.ex("let d.b = 2").unwrap();
    s.ex("let l = [1, 2, 3]").unwrap();
    s.ex("let l[0] = 9").unwrap();
    s.ex("echo d l").unwrap();
    assert_eq!(msg(&s), "{'a': 1, 'b': 2} [9, 2, 3]");
}

#[test]
fn compound_assignment_matches_vim_arithmetic_and_aliases() {
    let mut s = session();
    s.ex("let g:big = 9223372036854775807").unwrap();
    s.ex("let g:big += 1").unwrap();
    assert_eq!(number(&s, "big"), i64::MIN);
    s.ex("let g:min = 0 - 9223372036854775807 - 1").unwrap();
    s.ex("let g:min /= -1").unwrap();
    assert_eq!(number(&s, "min"), i64::MAX);
    s.ex("let g:zero = 5").unwrap();
    s.ex("let g:zero /= 0").unwrap();
    assert_eq!(number(&s, "zero"), i64::MAX);
    s.ex("let g:rem = 5").unwrap();
    s.ex("let g:rem %= 0").unwrap();
    assert_eq!(number(&s, "rem"), 0);

    s.ex("let g:num = 5.5").unwrap();
    s.ex("let g:num += 2").unwrap();
    assert_eq!(global_string(&s, "num"), "7.5");
    s.ex("let g:num -= 1").unwrap();
    assert_eq!(global_string(&s, "num"), "6.5");
    s.ex("let g:num *= 2").unwrap();
    assert_eq!(global_string(&s, "num"), "13.0");
    s.ex("let g:num /= 2").unwrap();
    assert_eq!(global_string(&s, "num"), "6.5");

    s.ex("let g:list_a = [1]").unwrap();
    s.ex("let g:list_b = g:list_a").unwrap();
    s.ex("let g:list_a += [2]").unwrap();
    assert_eq!(global_string(&s, "list_a"), "[1, 2]");
    assert_eq!(global_string(&s, "list_b"), "[1, 2]");
    s.ex("let g:bytes = 0z01").unwrap();
    s.ex("let g:bytes += 0z02").unwrap();
    assert_eq!(global_string(&s, "bytes"), "0z0102");
}

// ------------------------------------------------------------ control flow

#[test]
fn if_elseif_else_branches() {
    let mut s = session();
    s.ex("let n = 2").unwrap();
    s.ex("if n == 1 | echo 'one' | elseif n == 2 | echo 'two' | else | echo 'many' | endif")
        .unwrap();
    assert_eq!(msg(&s), "two");
}

#[test]
fn while_loop_with_break_and_continue() {
    let dir = temp_dir("while");
    let path = dir.join("loop.vim");
    std::fs::write(
        &path,
        "let i = 0\n\
         let out = ''\n\
         while i < 10\n\
           let i += 1\n\
           if i == 3\n\
             continue\n\
           endif\n\
           if i == 6\n\
             break\n\
           endif\n\
           let out .= i\n\
         endwhile\n\
         echomsg out\n",
    )
    .unwrap();
    let mut s = session();
    s.source(&path).unwrap();
    assert_eq!(msg(&s), "1245");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn for_loop_over_list_and_range() {
    let dir = temp_dir("for");
    let path = dir.join("for.vim");
    std::fs::write(
        &path,
        "let out = []\n\
         for x in range(1, 3)\n\
           call add(out, x * 2)\n\
         endfor\n\
         echomsg string(out)\n",
    )
    .unwrap();
    let mut s = session();
    s.source(&path).unwrap();
    assert_eq!(msg(&s), "[2, 4, 6]");
    let _ = std::fs::remove_dir_all(&dir);
}

// -------------------------------------------------------------- functions

#[test]
fn functions_with_args_varargs_and_return() {
    let dir = temp_dir("func");
    let path = dir.join("func.vim");
    std::fs::write(
        &path,
        "function! s:Sum(a, b)\n\
           return a:a + a:b\n\
         endfunction\n\
         function! s:Count(first, ...)\n\
           return a:first + a:0\n\
         endfunction\n\
         echomsg s:Sum(2, 3)\n\
         echomsg s:Count(10, 1, 2, 3)\n",
    )
    .unwrap();
    let mut s = session();
    s.source(&path).unwrap();
    assert_eq!(msg(&s), "5\n13");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lambdas_and_functional_builtins() {
    let mut s = session();
    s.ex("echo map([1, 2, 3], {i, v -> v * 10})").unwrap();
    s.ex("echo filter([1, 2, 3, 4], {i, v -> v % 2 == 0})")
        .unwrap();
    s.ex("let Add = {a, b -> a + b}").unwrap();
    s.ex("echo Add(2, 5)").unwrap();
    assert_eq!(msg(&s), "[10, 20, 30]\n[2, 4]\n7");
    let err = s
        .ex("let g:bad_lambda = {a, b -> a . b}('one')")
        .unwrap_err();
    assert_eq!(err.code, "E119");
    s.ex("let g:VarFn = {a, ... -> a . ':' . a:0}").unwrap();
    s.ex("let g:var_result = g:VarFn('x', 'y', 'z')").unwrap();
    assert_eq!(global_string(&s, "var_result"), "x:2");
}

#[test]
fn legacy_function_and_call_bind_dictionary_self() {
    let dir = temp_dir("func_dict_self");
    let path = dir.join("func_dict.vim");
    std::fs::write(
        &path,
        "function! s:Get() dict\n\
         return get(self, 'x', -1)\n\
         endfunction\n\
         let s:d = {'x': 42}\n\
         let g:r1 = call(function('s:Get', [], s:d), [])\n\
         let g:r2 = call('s:Get', [], s:d)\n\
         let g:r3 = call(function('s:Get'), [], s:d)\n\
         let g:r4 = function('s:Get', [], s:d)()\n\
         let g:r5 = function(function('strlen'))('abc')\n\
         let g:caught = ''\n\
         try\n\
           call call('s:Get', [])\n\
         catch\n\
           let g:caught = v:exception\n\
         endtry\n",
    )
    .unwrap();
    let mut s = session();
    s.source(&path).unwrap();
    for name in ["r1", "r2", "r3", "r4"] {
        assert_eq!(number(&s, name), 42, "g:{name}");
    }
    assert_eq!(number(&s, "r5"), 3);
    assert!(global_string(&s, "caught").contains("E725"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn legacy_map_filter_handle_list_keys_and_strings_blobs() {
    let mut s = session();
    s.ex("let g:mapped = map([10, 20], 'v:key')").unwrap();
    assert_eq!(global_string(&s, "mapped"), "[0, 1]");
    s.ex("let g:filtered = filter([10, 20, 30], 'v:key > 0')")
        .unwrap();
    assert_eq!(global_string(&s, "filtered"), "[20, 30]");
    s.ex("let g:upper = map('abc', 'toupper(v:val)')").unwrap();
    assert_eq!(global_string(&s, "upper"), "ABC");
    s.ex("let g:doubled = map('abc', {k, v -> v . v})").unwrap();
    assert_eq!(global_string(&s, "doubled"), "aabbcc");
    s.ex("let g:bytes_filtered = filter(0z010203, 'v:val != 2')")
        .unwrap();
    assert_eq!(global_string(&s, "bytes_filtered"), "0z0103");
    s.ex("let g:bytes_mapped = map(0z010203, 'v:val + 1')")
        .unwrap();
    assert_eq!(global_string(&s, "bytes_mapped"), "0z020304");
}

#[test]
fn legacy_sort_modes_match_vim() {
    let mut s = session();
    s.ex("let g:n = sort(['10', '2'], 'n')").unwrap();
    assert_eq!(global_string(&s, "n"), "['10', '2']");
    s.ex("let g:n2 = sort([5, '3', 1], 'n')").unwrap();
    assert_eq!(global_string(&s, "n2"), "['3', 1, 5]");
    s.ex("let g:def = sort([2, '10'])").unwrap();
    assert_eq!(global_string(&s, "def"), "['10', 2]");
    s.ex("let g:def2 = sort([10, 2, 'a'])").unwrap();
    assert_eq!(global_string(&s, "def2"), "['a', 10, 2]");
    let err = s
        .ex("let g:badfloat = sort(['1.5', '2.5'], 'f')")
        .unwrap_err();
    assert_eq!(err.code, "E892");
    let err = s.ex("let g:badnum = sort([1.5, 2], 'N')").unwrap_err();
    assert_eq!(err.code, "E805");
}

#[test]
fn legacy_deepcopy_preserves_shared_and_cyclic_containers() {
    let mut s = session();
    s.ex("let g:a = [1]").unwrap();
    s.ex("let g:src = [g:a, g:a]").unwrap();
    s.ex("let g:copy = deepcopy(g:src)").unwrap();
    s.ex("let g:shared_copy = g:copy[0] is g:copy[1]").unwrap();
    s.ex("let g:shared_src = g:copy[0] is g:a").unwrap();
    assert_eq!(number(&s, "shared_copy"), 1);
    assert_eq!(number(&s, "shared_src"), 0);

    s.ex("let g:cyc = []").unwrap();
    s.ex("call add(g:cyc, 1)").unwrap();
    s.ex("call add(g:cyc, g:cyc)").unwrap();
    s.ex("let g:cyc_copy = deepcopy(g:cyc)").unwrap();
    s.ex("let g:self_copy = g:cyc_copy[1] is g:cyc_copy")
        .unwrap();
    s.ex("let g:self_src = g:cyc_copy[1] is g:cyc").unwrap();
    assert_eq!(number(&s, "self_copy"), 1);
    assert_eq!(number(&s, "self_src"), 0);
}

#[test]
fn legacy_str2float_parses_vim_prefixes() {
    let mut s = session();
    s.ex("let g:sf1 = str2float('1.5xyz')").unwrap();
    s.ex("let g:sf2 = str2float('0x10')").unwrap();
    s.ex("let g:sf3 = str2float(\"1'000.5\", 1)").unwrap();
    s.ex("let g:sf4 = str2float('1,5')").unwrap();
    s.ex("let g:sf5 = str2float('1e')").unwrap();
    for (name, expected) in [
        ("sf1", "1.5"),
        ("sf2", "16.0"),
        ("sf3", "1000.5"),
        ("sf4", "1.0"),
        ("sf5", "1.0"),
    ] {
        assert_eq!(global_string(&s, name), expected, "g:{name}");
    }
}

#[test]
fn legacy_string_part_and_index_edges_match_vim() {
    let mut s = session();
    s.ex("let g:sp1 = strpart('abcdef', -2, 3)").unwrap();
    s.ex("let g:sp2 = strcharpart('abcdef', -2, 3)").unwrap();
    s.ex("let g:sp3 = strpart('héllo', 1, 2, 1)").unwrap();
    s.ex("let g:sp4 = strcharpart('e' . nr2char(769) . 'x', 0, 2, 1)")
        .unwrap();
    s.ex("let g:si1 = stridx('abc', '', 3)").unwrap();
    s.ex("let g:si2 = strridx('abcabc', 'a', 2)").unwrap();
    s.ex("let g:si3 = strridx('abcabc', 'bc', 4)").unwrap();
    s.ex("let g:si4 = strridx('abcabc', '', 99)").unwrap();
    assert_eq!(global_string(&s, "sp1"), "a");
    assert_eq!(global_string(&s, "sp2"), "a");
    assert_eq!(global_string(&s, "sp3"), "él");
    assert_eq!(global_string(&s, "sp4"), "e\u{301}x");
    assert_eq!(number(&s, "si1"), -1);
    assert_eq!(number(&s, "si2"), 0);
    assert_eq!(number(&s, "si3"), 4);
    assert_eq!(number(&s, "si4"), 99);
}

#[test]
fn legacy_match_family_supports_counts_and_lists() {
    let mut s = session();
    s.ex("let g:m1 = match('abcabc', 'a', 0, 2)").unwrap();
    s.ex("let g:m2 = matchend('abcabc', 'a', 0, 2)").unwrap();
    s.ex("let g:m3 = matchstr('a1b2', '\\d', 0, 2)").unwrap();
    s.ex("let g:m4 = match(['foo', 'bar', 'baz'], 'ba')")
        .unwrap();
    s.ex("let g:m5 = matchstr(['foo', 'bar', 'baz'], 'ba')")
        .unwrap();
    s.ex("let g:m6 = string(matchstrpos(['a', 'b', 'a'], 'a', -1))")
        .unwrap();
    assert_eq!(number(&s, "m1"), 3);
    assert_eq!(number(&s, "m2"), 4);
    assert_eq!(global_string(&s, "m3"), "2");
    assert_eq!(number(&s, "m4"), 1);
    assert_eq!(global_string(&s, "m5"), "bar");
    assert_eq!(global_string(&s, "m6"), "['a', 2, 0, 1]");
}

#[test]
fn function_listing_and_deletion() {
    let dir = temp_dir("delfunc");
    let path = dir.join("d.vim");
    std::fs::write(&path, "function! MyHelper()\n  return 1\nendfunction\n").unwrap();
    let mut s = session();
    s.source(&path).unwrap();
    s.ex("function").unwrap();
    assert!(msg(&s).contains("MyHelper"));
    s.ex("delfunction MyHelper").unwrap();
    assert_eq!(s.ex("MyHelper()").unwrap_err().code, "E492");
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------- exceptions

#[test]
fn try_catch_throw_and_finally() {
    let dir = temp_dir("try");
    let path = dir.join("t.vim");
    std::fs::write(
        &path,
        "let out = ''\n\
         try\n\
           throw 'boom'\n\
           let out .= 'unreachable'\n\
         catch /boom/\n\
           let out .= 'caught'\n\
         finally\n\
           let out .= '-done'\n\
         endtry\n\
         echomsg out\n",
    )
    .unwrap();
    let mut s = session();
    s.source(&path).unwrap();
    assert_eq!(msg(&s), "caught-done");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn caught_error_inside_try() {
    let dir = temp_dir("try2");
    let path = dir.join("t.vim");
    std::fs::write(
        &path,
        "let out = 'none'\n\
         try\n\
           call undefined_function_xyz()\n\
         catch /E117/\n\
           let out = 'caught'\n\
         endtry\n\
         echomsg out\n",
    )
    .unwrap();
    let mut s = session();
    s.source(&path).unwrap();
    assert_eq!(msg(&s), "caught");
    let _ = std::fs::remove_dir_all(&dir);
}

// -------------------------------------------------------- execute and eval

#[test]
fn execute_builds_and_runs_commands() {
    let mut s = session();
    s.ex("let opt = 'tabstop'").unwrap();
    s.ex("execute 'set ' . opt . '=3'").unwrap();
    assert_eq!(s.editor.options.num_or("tabstop", 0), 3);
    s.ex("echo eval('1 + 2')").unwrap();
    assert_eq!(msg(&s), "3");
}

// ------------------------------------------------------------- autoload

#[test]
fn autoload_function_loads_on_first_call() {
    let dir = temp_dir("autoload");
    let autoload = dir.join("autoload");
    std::fs::create_dir_all(&autoload).unwrap();
    std::fs::write(
        autoload.join("demo.vim"),
        "function! demo#hello(name)\n  return 'hi ' . a:name\nendfunction\n",
    )
    .unwrap();
    let mut s = session();
    s.ex(&format!("set runtimepath={}", dir.display())).unwrap();
    s.ex("echo demo#hello('vim')").unwrap();
    assert_eq!(msg(&s), "hi vim");
    let _ = std::fs::remove_dir_all(&dir);
}

// --------------------------------------------------------- runtime scripts

#[test]
fn sources_defaults_vim_cleanly() {
    let Some(script) = runtime_script("defaults.vim") else {
        return;
    };
    let mut s = session();
    let before = s.message_history().len();
    s.source(&script).unwrap();
    let errors: Vec<&str> = s.message_history()[before..]
        .iter()
        .filter(|m| m.contains("E1") || m.contains("E4") || m.contains("E5"))
        .map(|m| m.as_str())
        .collect();
    assert!(errors.is_empty(), "defaults.vim errors: {errors:?}");
    assert!(s.editor.options.bool_or("ruler", false));
    assert!(s.editor.options.bool_or("showcmd", false));
    assert!(s.editor.options.bool_or("wildmenu", false));
    assert_eq!(s.editor.options.num_or("history", 0), 200);
    assert_eq!(s.editor.options.num_or("scrolloff", 0), 5);
    // `map Q gq` from defaults.vim registered a normal-mode mapping.
    assert!(
        !s.editor
            .maps
            .entries_for(rvim_editor::MapMode::Normal)
            .is_empty()
    );
}

#[test]
fn sources_filetype_vim_cleanly() {
    let Some(script) = runtime_script("filetype.vim") else {
        return;
    };
    let mut s = session();
    let before = s.message_history().len();
    s.source(&script).unwrap();
    let errors: Vec<&str> = s.message_history()[before..]
        .iter()
        .filter(|m| m.contains("E1") || m.contains("E4") || m.contains("E5"))
        .map(|m| m.as_str())
        .collect();
    assert!(errors.is_empty(), "filetype.vim errors: {errors:?}");
    // The script registers hundreds of autocommands and two helper functions.
    assert!(
        s.editor.autocmds.entries().len() > 700,
        "expected >700 autocmds, got {}",
        s.editor.autocmds.entries().len()
    );
    assert!(s.viml.state.funcs.keys().any(|k| k.contains("StarSetf")));
    // `let did_load_filetypes = 1` and `g:ft_ignore_pat` are set.
    assert_eq!(
        s.viml.env.get_var("did_load_filetypes").unwrap(),
        Value::Number(1)
    );
    assert!(s.viml.env.get_var("g:ft_ignore_pat").is_some());
}

#[test]
fn script_scope_is_isolated_per_script() {
    let dir = temp_dir("sid");
    std::fs::write(
        dir.join("a.vim"),
        "let s:value = 'a'\nfunction! s:Get()\n  return s:value\nendfunction\nechomsg s:Get()\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("b.vim"),
        "if exists('s:value')\n  echomsg 'leaked'\nelse\n  echomsg 'isolated'\nendif\n",
    )
    .unwrap();
    let mut s = session();
    s.source(&dir.join("a.vim")).unwrap();
    s.source(&dir.join("b.vim")).unwrap();
    assert_eq!(msg(&s), "a\nisolated");
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------- host builtin functions

#[test]
fn buffer_and_line_builtins() {
    let mut s = session();
    s.ex("call setline(1, ['alpha', 'beta', 'gamma'])").unwrap();
    s.ex("echo getline(2)").unwrap();
    s.ex("echo getbufline(1, 1, 2)").unwrap();
    s.ex("call append(0, 'header')").unwrap();
    s.ex("echo getline(1)").unwrap();
    s.ex("call setbufline(1, 2, 'second')").unwrap();
    s.ex("echo getbufline(1, 1, 2)").unwrap();
    assert_eq!(
        msg(&s),
        "beta\n['alpha', 'beta']\nheader\n['header', 'second']"
    );
}

#[test]
fn buffer_query_and_position_builtins() {
    let path = std::env::temp_dir().join("rvim_m3_bufname.txt");
    std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
    let mut s = session();
    s.ex(&format!("edit {}", path.display())).unwrap();
    s.ex("echo bufname('%')").unwrap();
    s.ex("echo bufnr('%')").unwrap();
    s.ex("echo bufexists(bufnr('%'))").unwrap();
    s.ex("call setpos('.', [0, 2, 1, 0])").unwrap();
    s.ex("echo getcurpos()[1:2]").unwrap();
    s.ex("echo getpos('.')[1:2]").unwrap();
    s.ex("echo line2byte(2)").unwrap();
    s.ex("echo byte2line(5)").unwrap();
    s.ex("echo getbufinfo()[0].linecount").unwrap();
    let messages: Vec<&str> = s.message_history().iter().map(String::as_str).collect();
    assert!(
        messages.iter().any(|m| m.contains("rvim_m3_bufname.txt")),
        "bufname: {messages:?}"
    );
    // Buffer is 1, cursor after setpos is line 2 column 1.
    assert_eq!(messages[1], "1"); // the startup [No Name] buffer is reused for the first file
    assert_eq!(messages[2], "1");
    assert_eq!(messages[3], "[2, 1]");
    assert_eq!(messages[4], "[2, 1]");
    assert_eq!(messages[5], "5");
    assert_eq!(messages[6], "2");
    assert_eq!(messages[7], "3");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn register_builtins() {
    let mut s = session();
    s.ex("call setreg('a', ['x', 'y'], 'V')").unwrap();
    s.ex("echo getreg('a')").unwrap();
    s.ex("echo getregtype('a')").unwrap();
    s.ex("call setreg('b', 'text')").unwrap();
    s.ex("echo getregtype('b')").unwrap();
    let text = msg(&s);
    assert!(text.contains('x') && text.contains('y'), "getreg: {text:?}");
    assert!(text.contains("V") && text.contains('v'), "types: {text:?}");
}
