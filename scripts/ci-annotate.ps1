# Re-emit cargo-test failures as GitHub workflow annotations.
#
# Job logs on this repository need a signed-in session, but annotations are
# readable through the public checks API, so a red CI run stays diagnosable.
# Called from the workflow's test steps with the captured test output.
#
# One annotation per failing test (name plus its panic/assertion text), then a
# notice listing them, so nothing depends on a long multi-line command.
param([string]$Path = 'test-output.txt')

$ErrorActionPreference = 'Stop'
if (-not (Test-Path -LiteralPath $Path)) {
    Write-Host "::error::test output file $Path is missing"
    exit 0
}
$lines = Get-Content -LiteralPath $Path
$failing = @()
for ($i = 0; $i -lt $lines.Count; $i++) {
    if ($lines[$i] -notmatch '^---- (.+) stdout ----$') { continue }
    $name = $Matches[1]
    $failing += $name
    # The panic/assertion text follows the header, but cargo puts a blank line
    # (the captured stdout) between them: skip blanks until the text starts and
    # stop at the next test's header.
    $body = @()
    for ($j = $i + 1; $j -lt $lines.Count -and $body.Count -lt 3; $j++) {
        if ($lines[$j] -match '^\s*$') { continue }
        if ($lines[$j] -match '^---- ') { break }
        $body += $lines[$j].Trim()
    }
    $message = ($name + ' :: ' + ($body -join ' | ')).Replace("`r", ' ').Replace("`n", ' ')
    Write-Host "::error::$message"
}
if ($failing.Count -eq 0) {
    # Not a per-test failure (compile error, harness failure): attach the tail.
    $tail = ($lines | Select-Object -Last 20) -join ' | '
    $tail = $tail.Replace("`r", ' ').Replace("`n", ' | ')
    Write-Host "::error::test run failed without a test name: $tail"
} else {
    Write-Host ("::notice::failing tests: " + ($failing -join ', '))
}
