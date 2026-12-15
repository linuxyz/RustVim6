# RustVim GUI code review and improvement plan

Scope: `crates/rvim-gui` (`src/lib.rs`, `src/scrollbar.rs`, `src/win.rs`,
~2,760 lines) plus its integration points in `bin/rvim`, `rvim-app::tui`,
`rvim-term`, `rvim-ex`, and the embedded manifest.

Baseline at review time: `cargo test -p rvim-gui` = 27 passed; `cargo clippy
-p rvim-gui --all-targets` clean; workspace builds. The unsafe Win32/COM layer
is careful (matching Release, device-loss handling, capture ownership, surrogate
and IME handling with regression tests). Findings below are defects and gaps;
they do not change that the existing code is solid for its stated scope.

## Severity legend

- **P1 correctness** — loses data or breaks core Vim workflows.
- **P2 correctness / UX** — missing parity that real users hit.
- **P3 performance** — steady-state cost.
- **P4 polish / robustness** — theme fidelity, DPI, maintainability.

---

## P1 — Data loss on window close

### 1. WM_CLOSE only guards the *current* buffer; other modified buffers are discarded

`win.rs` WM_CLOSE:

```rust
if (*gui).tui.quit || !(*gui).tui.session.editor.current_buffer().is_changed() {
    DestroyWindow(hwnd);
} else {
    (*gui).tui.message = "E37: ...".to_string();
}
```

`current_buffer()` is one buffer. With a modified buffer in a background split,
another tab, or a hidden/`hidden` buffer, clicking **X** destroys the window and
the process exits; the editor session (and viminfo) is returned, but the unsaved
content is silently lost. `:qall` does this correctly
(`exec.rs:975`):

```rust
if ed.all_buffers().iter().any(|b| b.is_changed()) && !p.bang { ... }
```

Also: after the E37 message there is no way to force-close with the mouse
(repeated **X** keeps showing E37); the user must discover `:q!` / `:qa!`. GVim
offers a Yes/No/Cancel ("Save changes to ...?") dialog.

**Plan**
- Replace the predicate with the same guard as `:qall`:
  `editor.all_buffers().iter().any(|b| b.is_changed())`.
- On the first refusal, show a Win32 task/message dialog with **Save / Don't
  save / Cancel** (and ideally a list of modified buffer names). Save writes the
  current buffer through the same path as `:w`; "Don't save" maps to a forced
  quit (`:qa!`-equivalent / set `tui.quit` and close); Cancel returns to editing.
- Handle `WM_QUERYENDSESSION` the same way so logoff/shutdown does not kill a
  modified session without prompting (return `TRUE` only when safe).
- Add a unit test using two buffers (modify a non-current buffer, call the new
  `should_block_close` helper) — keep it free of message boxes by factoring the
  decision into a pure function.

---

## P2 — Input parity

### 2. Ctrl+[ (Esc), Ctrl+\ , Ctrl+], Ctrl+^, Ctrl+_ and Ctrl+@ do not work in the GUI

`translate_vkey` (`win.rs:2081`) handles only `Ctrl+A..Z`, a few navigation
keys, space, and `VK_OEM_6` (`]`). Everything else returns `None`, and
`WM_CHAR` filters control codes (`ch >= ' '`), so these keystrokes produce
nothing. The terminal front-end decodes them from bytes 0x1b and 0x1c-0x1f
(`rvim-term/src/key.rs:54,62`), so this is GUI/TUI parity loss. The most
important is **Ctrl+[ = Esc**, a core Vim habit (leave insert mode, cancel
ex/cmdline). Also affected:

| Key | VK (US) | Vim | Typical use |
|---|---|---|---|
| Ctrl+[ | OEM_4 | `C-[`/Esc | cancel |
| Ctrl+\ | OEM_5 | `C-\` | `:terminal`/prefix |
| Ctrl+] | OEM_6 | `C-]` | tags jump |
| Ctrl+^ | OEM_6 (+Shift) | `C-^` | alternate file |
| Ctrl+_ | OEM_MINUS (+Shift) | `C-_` | case/operator motions |
| Ctrl+@ | OEM_2 / 0 | `C-@` | repeat insert |

VK-only mapping is layout-dependent (OEM_4 is `[` on US but something else on
e.g. DE/FR keyboards).

**Plan**
- Prefer the **character produced with the Ctrl modifier** (the `WM_CHAR`
  wParam / ToUnicodeEx result) and encode the control code: `Ctrl+letter` ->
  1..26, `Ctrl+[`->0x1b (`ESC`), `Ctrl+\ ] ^ _` -> 0x1c..0x1f, `Ctrl+@`->0x00,
  mirroring `rvim-term/src/key.rs`. This automatically follows keyboard layouts
  and solves AltGr below.
- Keep the existing VK table as the fallback for non-printable navigation keys.
- Add tests that drive `WM_KEYDOWN`/`WM_CHAR` through `on_key`/`on_char` for
  these codes (extend the existing `InputWindow` test harness), asserting the
  resulting `Key::Special`.

### 3. Alt/Meta (`<M-...>` / `<A-...>`) cannot be typed at all

`on_char` returns early when `VK_MENU` is down, and `WM_SYSKEYDOWN` is routed to
`on_key`, whose `translate_vkey` has no Alt branch. So `<M-x>` mappings (and the
`M-` prefix the engine already understands — `keynames.rs`) are unreachable in
the GUI. AltGr (Ctrl+Alt) keys are also swallowed for the same reason, which
breaks `@\[]{}~` input on many European layouts.

**Plan**
- In `WM_SYSKEYDOWN`/`WM_SYSCHAR`, distinguish **AltGr** (right Alt presents as
  Ctrl+Alt) from a genuine Alt: derive the character with `ToUnicodeEx`, and if
  Ctrl is also down treat the combo as AltGr and commit the produced character
  via `WM_CHAR` instead of dropping it.
- For genuine Alt + printable, emit `Key::Special("M-<X>")`; add Alt navigation
  (`M-LEFT`, etc.) as needed.
- Preserve Alt+F4/Space system menu behavior (`DefWindowProcW`).
- Add tests for `<M-a>`, AltGr `@` (DE layout is hard to unit-test; at least
  cover the pure Alt path and the Ctrl+Alt "is AltGr" classifier).

### 4. Shift+Tab is not recognized

`translate_vkey` returns `"TAB"` for `VK_TAB` regardless of Shift; `S-TAB` is
never produced (used by plugins and wildmenu reverse cycling).

**Plan**: when Shift is held with `VK_TAB`, emit `S-TAB`. Add a unit test.

### 5. Mouse is scroll/scrollbar-only

There is no click-to-position, selection, right-click menu, or middle-button
paste; `WM_RBUTTONDOWN`/`WM_MBUTTONDOWN`/`WM_LBUTTONDBLCLK` and
`WM_MOUSEHWHEEL` are unhandled. `GUI.md` already declares clicks/selection out
of scope, so this is a tracked enhancement rather than a hidden bug.

**Plan (ordered)**
1. Left click sets the edit cursor (grid `(row,col)` -> pane/text column,
   accounting for sign/fold gutter, tab expansion, wide cells, and pane focus),
   double-click selects a word.
2. Drag selection feeds the visual engine; reuse `selection_for` geometry in
   `tui.rs`.
3. Middle click pastes `*`; horizontal wheel scrolls sideways (only meaningful
   when `sidescroll`/wrap support exists).
4. Ensure the scrollbar hit-test keeps priority over text clicks (it already
   exists in `on_scrollbar_down`).

---

## P3 — Rendering efficiency

### 6. Full-screen repaint 10×/second, always

`WM_TIMER` (100 ms) calls `InvalidateRect` unconditionally (`on_timer`), even
when the window is unfocused, the blink phase is unchanged, and nothing
happened. Each `WM_PAINT` calls `gui_grid` (layout + folds + diff + syntax) and
then re-creates a DirectWrite `IDWriteTextLayout` for **every text run**
(`draw_text`), tearing them all down at end of draw. Cost scales with
`cols × rows` and syntax activity, not with what changed. With ClearType and
color glyphs this is measurable CPU/GPU and battery at idle.

**Plan**
- Gate the timer: invalidate only when the cursor blink should toggle, an m7
  job/channel/timer produced work, or focus changed. Do not pump m7 on a fixed
  100 ms cadence if it reports no pending work; otherwise keep the pump but skip
  the invalidate.
- Skip cursor-blink invalidation while `!self.focused` or the cursor is hidden.
- Cache layouts/runs keyed by `(text, font-index, style, scale)` with an LRU; or
  cache per-cell glyph runs per grid frame. At minimum, reuse a layout for
  identical repeated runs within a frame (status/blank rows repeat heavily).
- Consider invalidating only the cursor-cell rectangle between blink states.
- Add a micro-benchmark or an `RVIM_GUI_AUTOCLOSE_MS` frame-time log to quantify
  idle CPU before/after.

### 7. Clipboard queried on every key

`feed()` calls `sync_register_from_clipboard()` first and
`sync_clipboard_from_register()` after every key — each invokes
`GetClipboardSequenceNumber`/`OpenClipboard`, plus clipboard alloc/copy on
yanks. Mostly cheap, but unnecessary on plain typing and can contend with other
applications holding the clipboard open.

**Plan**: keep the sequence-number check (it short-circuits), but skip the read
on every key and instead sync (a) on focus regain (`WM_SETFOCUS`) and paste, and
(b) on explicit yank/delete into `*`/`+`. Verify the documented external-change
behavior still works with a test.

---

## P4 — Fidelity, DPI, robustness, structure

### 8. Clear/background ignores the colorscheme background

`paint()` always clears the target to the hardcoded `DEFAULT_BG` `(30,30,30)`.
Grid cells are individually painted with the theme/Normal background, so the
normal area is fine, but (a) any fractional remainder when client pixels don't
divide evenly by cell size keeps the hardcoded color, and (b) the model assumes
every cell is painted. This diverges from a `Normal`-background colorscheme and
is fragile.

**Plan**: read the resolved `Normal` background once per frame (already computed
in `refresh_theme`) and clear with that; only fall back to `DEFAULT_BG` when
unset. Same for the hardcoded scrollbar-neutral `(190,190,190)` (consider a
fixed neutral or a `Cursor`/scrollbar highlight later).

### 9. Underline thickness/position not DPI-scaled

Underlines are drawn at fixed `cell_h-2 .. cell_h-1` px regardless of `scale`,
so at 150%/200% they stay 1 physical px and detach from the glyph baseline.
`guisp`/undercurl and strikethrough are also absent (the terminal `Style` model
itself lacks these attributes).

**Plan**: scale the underline rect by `self.scale` (and derive from layout
baseline metrics if practical). Undercurl/strikethrough/`sp` first need
`rvim-term::Style` fields — track separately as a cross-crate change.

### 10. IME composition font ignores monitor DPI

`ime_logfont` computes `lfHeight` with a hardcoded `96.0/72.0 * self.scale`;
`self.scale` is the last-known window scale (usually correct after
`update_metrics`), but the native IME window is a separate HDC and the constant
96 is duplicated rather than taken from the message/window DPI. At initial
composition before the first `WM_DPICHANGED`, or with multi-monitor moves, the
IME window can render at the wrong size.

**Plan**: compute point→pixel from the DPI used by `update_metrics_at` (store
the effective DPI on `Gui`), reuse that single source in `ime_logfont`,
`make_formats`, and `choose_font` (which also hardcodes 96).

### 11. Window title is static

Title is the literal `"RustVim"` and never reflects file name, `+`/`-` flags,
mode, or `titlestring`. There is no `:set title` behavior.

**Plan**: after each `feed`/paint, call `SetWindowTextW` from a small title
formatter (mirror the statusline file/modified information already built in
`tui::statusline_for`), only when the string changes.

### 12. Hardcoded initial size and no geometry persistence

`CreateWindowExW(1100, 720)` with `CW_USEDEFAULT` position; size/position are
not restored across sessions.

**Plan**: optionally honor `'lines'`/`'columns'` (in cells × cell metrics) for
the initial size; persist/restore window rect (e.g. via the existing
session/viminfo path) as a later enhancement.

### 13. Process model: console subsystem + `FreeConsole`

Documented already. `--gui` detaches the console rather than being a true
windowed app, so a console window may flash and `rvim.exe` is not a proper
`WINDOWS_SUBSYSTEM` binary.

**Plan**: add a `rvim-gui.exe`/`#![windows_subsystem="windows"]` launcher target
(or a second bin) for GUI launches, keeping the console `rvim.exe` for TUI.

### 14. Maintainability — `win.rs` is one 2,664-line file mixing concerns

The file combines window lifecycle, the WndProc state machine, input/VK
translation, IME, clipboard, font parsing/selection, DWrite/D2D resource
management, and painting.

**Plan (mechanical, low-risk refactor split)**
- `font.rs` — `FontSpec`, `parse_font*`, `font_string`, `make_formats`,
  `resolve_font_family`, `font_face_from_format`, `measure_*`, `choose_font`.
- `input.rs` — `translate_vkey`, `decode_char`, Alt/AltGr classification.
- `ime.rs` — COMPOSITIONSTRING/CandidateForm externs, `composition_string`,
  `update_ime_window`, `ime_logfont`, composition handlers.
- `clipboard.rs` — read/write/normalize.
- `render.rs` — `paint`, runs, `draw_text`, `draw_cursor`, brushes, colors.
- `window.rs`/`run.rs` — `Gui`, `wndproc`, message loop, target/device-loss.
Move the corresponding unit tests with each module; keep `scrollbar.rs`.

### 15. Minor cleanups

- `Box::leak(wide(...))` for the class/title strings in `create_window` leaks
  once per process. Register once with a static, or pass class name as a static
  literal and only create the title per window (then it is owned by `CreateWindow`
  semantics only for the duration of the call — keep a named static to be safe).
- `choose_font(current, _wide)` ignores `wide`; today harmless (the correct
  current spec is passed), but either honor it for dialog title/initial
  selection or rename to `_current` clarity.
- `draw_cursor` ends with `let _ = fg;` — leftover; fold `fg` usage so the
  warning suppression is unnecessary.
- `DIALOG_OWNER` is a process-global atomic; acceptable for one window, but
  document the single-window assumption or remove it by routing ownership
  through the hook signature.
- `update_ime_window()` is invoked every paint while focused (see #6); move it
  to cursor-move/focus/DPI events.
- `draw_scrollbars` iterates a `clone()` of the bar vec; iterate by index/ref to
  avoid per-frame copies.

---

## Suggested order of work

1. **P1 #1** close guard + Save/Don't-save/Cancel + `WM_QUERYENDSESSION` (data
   loss; small, well-contained).
2. **P2 #2/#3/#4** keyboard parity, character-based with a pure testable
   decoder (Ctrl punctuation/Esc, Alt/Meta+AltGr, Shift-Tab). Highest day-to-day
   Vim parity win.
3. **P3 #6/#7** stop the always-on 100 ms repaint and per-key clipboard work;
   then layout/run caching. Measure idle CPU before/after.
4. **P2 #5** mouse click/position then selection (larger feature; benefits from
   the #6 frame work landing first).
5. **P4 #8-#15** colorscheme background, DPI-scaled decorations, title, and the
   module split; bundle the trivial cleanups (#15) with whichever PR is nearby.

## Already good (keep)

- Clear COM/D2D ownership with matched `release()`, device-loss
  (`D2DERR_RECREATE_TARGET`) rebuild, brush invalidation on target loss.
- PerMonitorV2 manifest and explicit handling of `WM_DPICHANGED` using the
  authoritative wParam DPI.
- UTF-16 surrogate decoding and a well-tested IMM32 flow (preedit forwarded,
  result consumed once, cancel/end delegated) — strong regression coverage.
- Overlay scrollbar geometry is platform-independent, unit-tested, DPI-aware,
  and correctly preserves native capture during window move/resize.
- Font dialog GDI-name → DirectWrite family resolution, fractional sizes and
  numeric weights; explicit wide-font size survives primary/DPI changes.
- Fold-aware `gui_scroll_to`, wheel remainder accumulation, pointer pane
  selection without moving the edit cursor.

---

## Resolution (implemented, with tests)

| Item | Status | Notes |
|---|---|---|
| P1 #1 close guard | fixed | `any_modified` mirrors the `:qall` guard; Save / Don't save / Cancel dialog; `WM_QUERYENDSESSION` guarded the same way. `:wqall` now reports E32 and does not quit when a changed buffer is unnamed (it previously skipped that buffer and quit). Tests in `win.rs` and `exec.rs`. |
| P2 #2 Ctrl punctuation / Esc | fixed | C0 control codes are decoded in `WM_CHAR` through the shared `rvim_term::key::control_key` table, so `Ctrl+[` is Esc, `Ctrl+\ ] ^ _` are `C-\ C-] C-^ C-_`, `Ctrl+@` is `C-@`, and `Ctrl+letter` is `C-A..C-Z`, layout-aware. The VK table keeps navigation/function keys and `Ctrl+Space`. Tests: `win.rs`, `rvim-term`. |
| P3 #3 Alt/Meta + AltGr | fixed | Ctrl+Alt is classified as AltGr and commits the produced character; genuine Alt produces `M-X` through `WM_SYSCHAR`; Alt+F4 and Alt+Space stay with `DefWindowProc` (system menu/close). Duplicate `WM_CHAR` after a delivered `WM_SYSCHAR` is dropped. |
| P2 #4 Shift+Tab | already worked | The VK table already prefixes `S-` when Shift is held; `S-TAB` is now pinned by a test instead of changing behavior. |
| P2 #5 mouse | fixed (partly) | Left click positions the cursor and focuses the pane (tabline/gutter/folds/tabs/wide cells/left scroll); double click selects the word; triple click selects the line; drag extends a character-wise selection; middle click pastes `*`. Right-click menu and horizontal wheel remain out of scope (`sidescroll` is not implemented); `selection_for` still paints Visual-line as a column span (pre-existing). |
| P3 #6 repaint | fixed | The 100 ms timer advances the blink only while focused and invalidates only when a blink toggled or `m7::pump` reported work; DirectWrite layouts are cached (bounded LRU) and reused across frames. |
| P3 #7 clipboard | fixed | Per-key register→clipboard check compares by reference instead of cloning the yanked text; external clipboard changes are also picked up on `WM_SETFOCUS` and before paste. |
| P4 #8 background | fixed | The frame is cleared with the resolved `Normal` background; per-cell fills compare against that color. |
| P4 #9 underline | fixed | Underline thickness/position scale with the DPI factor (1 px at 100%, 2 px at 150%/200%). Undercurl/strikethrough still need `rvim_term::Style` fields (tracked separately). |
| P4 #10 IME DPI | fixed | `Gui` stores the effective DPI; `points_to_px` is the single conversion for text formats, the IME `LOGFONT` and the font dialog. |
| P4 #11 window title | fixed | `{buffer} [+] - {MODE} - RustVim`, updated only when it changes. |
| P4 #12 size/geometry | fixed (persistence) | Window rect and maximized state are saved on close and restored at launch, ignoring positions no monitor can show. `'lines'`/`'columns'` are not options in this codebase, so the default 1100x720 replaces the bare hardcoded values. |
| P4 #13 console subsystem | deferred | Requires a second `rvim-gui.exe` bin target plus packaging/release changes; remains documented in `GUI.md`. |
| P4 #14 module split | deferred | Mechanical refactor best done in its own change, separate from the behavior fixes above. |
| P4 #15 cleanups | fixed | Class-name leak comment; title leak removed (local buffer); unused `let _ = fg` removed; IME window/font re-sent only on caret/focus/DPI changes; scrollbar loop no longer clones the bar vec; `DIALOG_OWNER` single-window assumption documented; `_wide` documented. |

Also fixed while validating the above (not in this review): key-triggered errors now
reach the GUI message line (the GUI dropped `feed_key` errors), and `:edit {file}`
honors `'hidden'` when abandoning a modified buffer, matching `:close`/`:tabclose`
and Vim.
