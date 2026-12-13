# Batch smoke gate for RustVim.
#
# Runs the headless `-es` and scripted `--keys` front-ends against real scenarios
# and asserts the observable outcome (exit code, disk contents, messages).
# Exits non-zero when any check fails, so scripts/ci.ps1 can gate on it.
#
# The vendored Vim baseline is not versioned (scripts/fetch-reference.ps1); the
# scenarios that need its runtime scripts are skipped when it is missing.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)
$exe = Join-Path (Get-Location) 'target\debug\rvim.exe'
if (-not (Test-Path -LiteralPath $exe)) {
    Write-Host "missing $exe; run 'cargo build' first" -ForegroundColor Red
    exit 1
}

$script:checks = 0
$script:failures = 0

function Check([string]$label, [bool]$condition) {
    $script:checks++
    if ($condition) {
        Write-Host "ok   $label"
    } else {
        $script:failures++
        Write-Host "FAIL $label" -ForegroundColor Red
    }
}

function Check-Eq([string]$label, $expected, $actual) {
    $script:checks++
    if ("$expected" -eq "$actual") {
        Write-Host "ok   $label"
    } else {
        $script:failures++
        Write-Host "FAIL $label (expected [$expected], got [$actual])" -ForegroundColor Red
    }
}

function Check-Match([string]$label, [string]$pattern, [string]$text) {
    $script:checks++
    if ($text -match $pattern) {
        Write-Host "ok   $label"
    } else {
        $script:failures++
        Write-Host "FAIL $label (no match for /$pattern/ in [$text])" -ForegroundColor Red
    }
}

# Run rvim with optional stdin lines; returns exit code and merged output.
function Invoke-Rvim {
    param([string[]]$Arguments, [string[]]$InputLines = @())
    $output = $InputLines | & $exe @Arguments 2>&1
    return [pscustomobject]@{
        Code   = $LASTEXITCODE
        Output = (($output | Out-String).Trim())
    }
}

function Write-NoBom([string]$path, [string]$text) {
    # Windows PowerShell's -Encoding utf8 writes a BOM; scripts should be plain
    # UTF-8. (rvim tolerates a BOM too, but the smoke files mirror real vimrcs.)
    [System.IO.File]::WriteAllText($path, $text, (New-Object System.Text.UTF8Encoding($false)))
}

# File contents with CRLF normalised and trailing newlines dropped, so a check
# compares text rather than the writer's end-of-file convention.
function Read-Text([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return '' }
    ((Get-Content -LiteralPath $path -Raw) -replace "`r", '').TrimEnd("`n")
}

$work = Join-Path $env:TEMP 'rvim_smoke'
New-Item -ItemType Directory -Force -Path $work | Out-Null
$hasReference = Test-Path (Join-Path (Get-Location) 'reference\vim\runtime\filetype.vim')

# --- 1. version -----------------------------------------------------------
Write-Host '--- 1. --version ---'
$r = Invoke-Rvim @('--version')
Check-Eq 'version exits 0' 0 $r.Code
Check-Match 'version names RustVim' 'RustVim' $r.Output
Check-Match 'version reports the Vim baseline' 'v8\.2\.5172' $r.Output

# --- 2. batch edit --------------------------------------------------------
Write-Host '--- 2. -es set + print range ---'
$f1 = Join-Path $work 'sample.txt'
Write-NoBom $f1 "alpha`nbeta`ngamma`ndelta`n"
$r = Invoke-Rvim @('-es', '-c', 'set et tabstop=4', '-c', '2,3p', $f1)
Check-Eq 'print range exits 0' 0 $r.Code
Check-Match 'print range shows line 2' 'beta' $r.Output
Check-Match 'print range shows line 3' 'gamma' $r.Output

# --- 3. substitute then write --------------------------------------------
Write-Host '--- 3. substitute then write ---'
$f2 = Join-Path $work 'sub.txt'
Write-NoBom $f2 'cat bat cat'
$r = Invoke-Rvim @('-es', '-c', '%s/cat/dog/g', '-c', 'wq', $f2)
Check-Eq 'substitute exits 0' 0 $r.Code
Check-Eq 'substitute rewrote the file' 'dog bat dog' (Read-Text $f2)

# --- 4. stdin script ------------------------------------------------------
Write-Host '--- 4. delete line via stdin ---'
$f3 = Join-Path $work 'del.txt'
Write-NoBom $f3 "a`nb`nc"
$r = Invoke-Rvim @('-es', $f3) @('1d', 'wq')
Check-Eq 'stdin script exits 0' 0 $r.Code
Check-Eq 'stdin script deleted line 1' "b`nc" (Read-Text $f3)

# --- 5. unknown command ---------------------------------------------------
Write-Host '--- 5. unknown command ---'
$r = Invoke-Rvim @('-es', '-c', 'boguscmd', '-c', 'q')
Check 'unknown command exits non-zero' ($r.Code -ne 0)

# --- 6. dirty buffer ------------------------------------------------------
Write-Host '--- 6. dirty buffer blocks :q ---'
$f4 = Join-Path $work 'dirty.txt'
Write-NoBom $f4 'x'
$r = Invoke-Rvim @('-es', '-c', 's/x/y/', '-c', 'q', $f4)
Check 'plain :q on a modified buffer fails' ($r.Code -ne 0)
$r = Invoke-Rvim @('-es', '-c', 's/x/y/', '-c', 'q!', $f4)
Check-Eq ':q! succeeds' 0 $r.Code

# --- 7. vimrc -------------------------------------------------------------
Write-Host '--- 7. -u vimrc sources options, mappings and user commands ---'
$vimrc = Join-Path $work 'vimrc'
Write-NoBom $vimrc @'
" M2 smoke vimrc
set expandtab shiftwidth=2
nmap ,w :write<CR>
command -nargs=1 Greet echomsg '<args>'
autocmd BufRead *.log setlocal nowrap
'@
$r = Invoke-Rvim @('-es', '-u', $vimrc, '-c', 'Greet hello-from-vimrc', '-c', 'set sw?')
Check-Eq 'vimrc run exits 0' 0 $r.Code
Check-Match 'vimrc user command ran' 'hello-from-vimrc' $r.Output
Check-Match 'vimrc option took effect' 'shiftwidth=2' $r.Output

# --- 8. :g / :v -----------------------------------------------------------
Write-Host '--- 8. :g deletes matching lines ---'
$f5 = Join-Path $work 'glob.txt'
Write-NoBom $f5 "alpha`nbeta`nalpha2"
$r = Invoke-Rvim @('-es', '-c', 'g/alpha/d', '-c', 'wq', $f5)
Check-Eq ':g exits 0' 0 $r.Code
Check-Eq ':g deleted the matching lines' 'beta' (Read-Text $f5)

# --- 9. :source honours :finish ------------------------------------------
Write-Host '--- 9. :source honours :finish ---'
$script = Join-Path $work 'script.vim'
Write-NoBom $script @'
set tabstop=3
finish
set tabstop=9
'@
$r = Invoke-Rvim @('-es', '-c', ('source ' + $script), '-c', 'set ts?')
Check-Eq ':source exits 0' 0 $r.Code
Check-Match ':finish stopped the script' 'tabstop=3' $r.Output

# --- 10. user command + map listing --------------------------------------
Write-Host '--- 10. user command and :nmap ---'
$r = Invoke-Rvim @('-es', '-c', "command -nargs=0 Hello echomsg 'hi-there'", '-c', 'Hello', '-c', 'nmap x dd', '-c', 'nmap')
Check-Eq 'user command exits 0' 0 $r.Code
Check-Match 'user command ran' 'hi-there' $r.Output
Check-Match ':nmap lists the mapping' 'x\s+dd' $r.Output

# --- 11. VimL -------------------------------------------------------------
Write-Host '--- 11. VimL functions, control flow, try/catch ---'
$viml = Join-Path $work 'viml.vim'
Write-NoBom $viml ((@(
    'function! s:Twice(x)', '  return a:x * 2', 'endfunction', 'let g:acc = []',
    'for i in range(1, 3)', '  call add(g:acc, s:Twice(i))', 'endfor', 'try',
    "  throw 'boom'", 'catch /boom/', "  call add(g:acc, 'caught')", 'finally',
    "  call add(g:acc, 'done')", 'endtry', 'echomsg string(g:acc)',
    "if s:Twice(3) == 6", "  echomsg 'math-ok'", 'endif'
) -join "`n") + "`n")
$r = Invoke-Rvim @('-es', '-S', $viml)
Check-Eq 'VimL script exits 0' 0 $r.Code
Check-Match 'loop result' '\[2, 4, 6' $r.Output
Check-Match 'catch/finally ran' 'caught' $r.Output
Check-Match 'arithmetic guard' 'math-ok' $r.Output

# --- 12. defaults.vim -----------------------------------------------------
Write-Host '--- 12. source the real defaults.vim ---'
if ($hasReference) {
    $defaults = Join-Path (Get-Location) 'reference\vim\runtime\defaults.vim'
    $r = Invoke-Rvim @('-es', '-u', $defaults, '-c', 'set ruler?')
    Check-Eq 'defaults.vim sources cleanly' 0 $r.Code
} else {
    Write-Host 'skip defaults.vim (reference/vim missing)'
}

# --- 13. errors in a sourced script --------------------------------------
Write-Host '--- 13. errors inside a sourced script fail the run ---'
$bad = Join-Path $work 'bad.vim'
Write-NoBom $bad "let g:ok = 1`nbogus_command_here`nlet g:after = 2"
$r = Invoke-Rvim @('-es', '-u', 'NONE', '-c', ('source ' + $bad), '-c', 'q')
Check-Eq 'sourced error exits 1' 1 $r.Code

# --- 14. --cmd ordering ---------------------------------------------------
Write-Host '--- 14. --cmd runs before the vimrc ---'
$vrc = Join-Path $work 'pre.vimrc'
Write-NoBom $vrc "echomsg 'vc:' . g:pre"
$r = Invoke-Rvim @('-es', '--cmd', "let g:pre = 'PRE'", '-u', $vrc, '-c', 'q')
Check-Eq '--cmd run exits 0' 0 $r.Code
Check-Match '--cmd ran before the vimrc' 'vc:PRE' $r.Output

# --- 15. +N ---------------------------------------------------------------
Write-Host '--- 15. +N jumps to a line, bare + jumps to the last line ---'
$f6 = Join-Path $work 'jump.txt'
Write-NoBom $f6 "one`ntwo`nthree"
$r = Invoke-Rvim @('-es', '-u', 'NONE', '+2', '-c', 'p', $f6, '-c', 'q')
Check-Eq '+2 exits 0' 0 $r.Code
Check-Match '+2 printed line two' 'two' $r.Output
$r = Invoke-Rvim @('-es', '-u', 'NONE', '+', '-c', 'p', $f6, '-c', 'q')
Check-Match 'bare + printed the last line' 'three' $r.Output

# --- 16. :silent! ---------------------------------------------------------
Write-Host '--- 16. :silent! suppresses the error ---'
$r = Invoke-Rvim @('-es', '-u', 'NONE', '-c', 'silent! boguscmd', '-c', 'q')
Check-Eq ':silent! exits 0' 0 $r.Code

# --- 17. addresses --------------------------------------------------------
Write-Host '--- 17. address-only lines and :v ---'
$f7 = Join-Path $work 'addr.txt'
Write-NoBom $f7 "alpha`nbeta`nalpha2"
$r = Invoke-Rvim @('-es', '-u', 'NONE', '-c', '1,2', $f7, '-c', 'q')
Check-Match 'address-only range prints lines' 'alpha' $r.Output
$r = Invoke-Rvim @('-es', '-u', 'NONE', '-c', 'v/alpha/d', '-c', '%p', '-c', 'q!', $f7)
Check-Match ':v deleted non-matching lines' 'alpha2' $r.Output

# --- 18. autocmds ---------------------------------------------------------
Write-Host '--- 18. autocmd events fire on open/write ---'
$f8 = Join-Path $work 'dispatch.py'
Write-NoBom $f8 'print(1)'
$r = Invoke-Rvim @('-es', '-u', 'NONE', '-c', "au BufRead * echo 'read-event'", '-c', "au BufWritePre * echo 'pre-event'", '-c', ('e ' + $f8), '-c', '1s/print/pass/', '-c', 'w')
Check-Eq 'autocmd run exits 0' 0 $r.Code
Check-Match 'BufRead fired' 'read-event' $r.Output
Check-Match 'BufWritePre fired' 'pre-event' $r.Output

# --- 19. filetype ---------------------------------------------------------
Write-Host '--- 19. :filetype on + real filetype.vim detection ---'
if ($hasReference) {
    $r = Invoke-Rvim @('-es', '-c', 'filetype on', '-c', ('e ' + $f8), '-c', 'set ft?')
    Check-Eq 'filetype detection exits 0' 0 $r.Code
    Check-Match 'python was detected' 'python' $r.Output
} else {
    Write-Host 'skip filetype detection (reference/vim missing)'
}

# --- 20. FileType chain ---------------------------------------------------
Write-Host '--- 20. FileType chain and VimL expression rules ---'
$r = Invoke-Rvim @('-es', '-u', 'NONE', '-c', 'au BufRead *.py setf python', '-c', "au FileType python echo 'ft:' . &ft", '-c', ('e ' + $f8), '-c', 'q!')
Check-Eq 'FileType chain exits 0' 0 $r.Code
Check-Match 'FileType fired with the filetype' 'ft:python' $r.Output
$r = Invoke-Rvim @('-es', '-u', 'NONE', '-c', 'echo 1 || 0', '-c', "echo 'a' . strlen('ab')", '-c', 'q')
Check-Eq 'expression rules exit 0' 0 $r.Code

# --- 21-23. TUI through --keys -------------------------------------------
Write-Host '--- 21. TUI: scripted keys edit and write ---'
$f9 = Join-Path $work 'tui.txt'
Write-NoBom $f9 "one`ntwo"
$r = Invoke-Rvim @('--keys', 'A!<Esc>:wq<CR>', '--cols', '30', '--rows', '6', $f9)
Check-Eq 'TUI edit exits 0' 0 $r.Code
Check-Eq 'TUI edit reached the disk' "one!`ntwo" ((Read-Text $f9) -replace "`r", '')

Write-Host '--- 22. TUI: screen shows buffer and statusline ---'
$r = Invoke-Rvim @('--keys', '<Nop>', '--cols', '24', '--rows', '5', $f9)
Check-Match 'screen shows buffer text' 'one!' $r.Output
Check-Match 'screen shows the status line' 'All' $r.Output

Write-Host '--- 23. TUI: mapping, dd and message line ---'
$r = Invoke-Rvim @('--keys', ':nmap Q dd<CR>Q', '--cols', '30', '--rows', '6', $f9)
Check-Eq 'TUI mapping run exits 0' 0 $r.Code
$r = Invoke-Rvim @('--keys', ':boguscmd<CR>', '--cols', '40', '--rows', '5', $f9)
Check-Eq 'TUI error exits 1' 1 $r.Code

# --- 24-31. M5 features ---------------------------------------------------
Write-Host '--- 24. M5: :split / :vsplit / <C-w> ---'
$f10 = Join-Path $work 'm5.txt'
Write-NoBom $f10 "alpha`nbeta`ngamma`ndelta"
$r = Invoke-Rvim @('--keys', ':split<CR>:vsplit<CR><C-w>w<C-w>w<C-w>c<C-w>c', '--cols', '40', '--rows', '10', $f10)
Check-Eq 'window commands exit 0' 0 $r.Code

Write-Host '--- 25. M5: tabpages ---'
$r = Invoke-Rvim @('--keys', ':tabnew<CR>:tabnext 1<CR>:tabprevious<CR>', '--cols', '60', '--rows', '8', $f10)
Check-Eq 'tabpage commands exit 0' 0 $r.Code

Write-Host '--- 26. M5: folds ---'
$r = Invoke-Rvim @('--keys', 'Vjzfzo:set foldcolumn=1<CR>zM', '--cols', '40', '--rows', '10', $f10)
Check-Eq 'fold commands exit 0' 0 $r.Code

Write-Host '--- 27. M5: visual mode and text objects ---'
$r = Invoke-Rvim @('--keys', 'viwd', '--cols', '30', '--rows', '6', $f10)
Check-Eq 'visual commands exit 0' 0 $r.Code

Write-Host '--- 28. M5: dot repeat ---'
$r = Invoke-Rvim @('--keys', 'ihello<Esc>.x', '--cols', '30', '--rows', '6', $f10)
Check-Eq 'dot repeat exits 0' 0 $r.Code

Write-Host '--- 29. M5: vimdiff ---'
$f11 = Join-Path $work 'm5b.txt'
Write-NoBom $f11 "alpha`nBETA`ngamma`ndelta"
$r = Invoke-Rvim @('-d', '--keys', ']c[c', '--cols', '70', '--rows', '10', $f10, $f11)
Check-Eq 'vimdiff exits 0' 0 $r.Code

Write-Host '--- 30. M5: quickfix ---'
$qf = ":cexpr ['" + ($f10 -replace '\\', '/') + ":2:1: m5 error']<CR>:copen<CR>:cnext<CR>:cclose<CR>"
$r = Invoke-Rvim @('--keys', $qf, '--cols', '70', '--rows', '12', $f10)
Check-Eq 'quickfix exits 0' 0 $r.Code

Write-Host '--- 31. M5: jumps/changes and viminfo round trip ---'
$vifile = Join-Path $work 'viminfo.txt'
$r = Invoke-Rvim @('-es', '-c', 'call setline(1, "x")', '-c', ('wviminfo ' + $vifile), '-c', 'q!', $f10)
Check-Eq 'wviminfo exits 0' 0 $r.Code
$r = Invoke-Rvim @('-es', '-c', 'jumps', '-c', 'changes', '-c', 'q', $f10)
Check-Eq 'jumps/changes exit 0' 0 $r.Code

# --- 32-34. review regressions -------------------------------------------
Write-Host '--- 32. :normal runs normal/insert/visual keys ---'
$f12 = Join-Path $work 'normal.txt'
Write-NoBom $f12 "one`ntwo`nthree"
$r = Invoke-Rvim @('-es', '-c', '%normal! A;', '-c', 'wq', $f12)
Check-Eq ':normal exits 0' 0 $r.Code
Check-Eq ':normal! A; appended to every line' "one;`ntwo;`nthree;" (Read-Text $f12)
$r = Invoke-Rvim @('-es', '-c', 'normal! VU', '-c', 'wq', $f12)
Check-Eq ':normal! VU exits 0' 0 $r.Code

Write-Host '--- 33. TUI: command-line history and insert-mode <C-w> ---'
$r = Invoke-Rvim @('--keys', ':echo 42<CR>:<Up><CR>', '--cols', '40', '--rows', '6', $f12)
Check-Eq 'history recall exits 0' 0 $r.Code
$r = Invoke-Rvim @('--keys', 'A foo bar<C-w>baz<Esc>', '--cols', '40', '--rows', '6', $f12)
Check-Eq 'insert <C-w> exits 0' 0 $r.Code

Write-Host '--- 34. TUI: relativenumber and scrolloff ---'
$r = Invoke-Rvim @('--keys', ':set rnu<CR>2G', '--cols', '20', '--rows', '8', $f12)
Check-Eq 'relativenumber exits 0' 0 $r.Code
$r = Invoke-Rvim @('--keys', ':set so=2<CR>3G', '--cols', '20', '--rows', '8', $f12)
Check-Eq 'scrolloff exits 0' 0 $r.Code

Write-Host ''
if ($script:failures -gt 0) {
    Write-Host "SMOKE FAILED: $script:failures of $script:checks checks failed" -ForegroundColor Red
    exit 1
}
Write-Host "SMOKE PASSED: $script:checks checks" -ForegroundColor Green
