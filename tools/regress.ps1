# TypeInput regression script (ASCII only on purpose: Windows PowerShell 5.1 reads
# non-BOM UTF-8 as ANSI and mangles Chinese, see docs/lessons.md).
#
# Usage (from anywhere, no admin needed for the tsfhost checks):
#   powershell -ExecutionPolicy Bypass -File tools\regress.ps1
#   powershell -ExecutionPolicy Bypass -File tools\regress.ps1 -SkipUnit
#
# Prereq: the TypeInput tip is installed (see ime\tools\install_tip.ps1) and the
# wanxiang user dir exists. If not, the real-engine tests skip themselves.

param(
    [switch]$SkipUnit,
    [string]$TipName = "main"
)

$ErrorActionPreference = "Stop"
$repo = Split-Path -Parent $PSScriptRoot
$ime = Join-Path $repo "ime"
$failed = 0

if (-not $env:TYPEINPUT_E2E_WANXIANG_DIR) {
    $wx = Join-Path $env:APPDATA "TypeInput\rime_wanxiang"
    if (-not (Test-Path $wx)) {
        Write-Host "Missing wanxiang user dir: $wx (follow README to copy and apply rime_layer.py first)" -ForegroundColor Red
        exit 2
    }
    $env:TYPEINPUT_E2E_WANXIANG_DIR = $wx
}
# Fail e2e instead of silently skipping when prerequisites are missing.
$env:TYPEINPUT_REQUIRE_E2E = "1"

if (-not $SkipUnit) {
    Write-Host "== cargo test --workspace ==" -ForegroundColor Cyan
    Push-Location $ime
    try {
        & cargo test --workspace --quiet
        if ($LASTEXITCODE -ne 0) { $failed++ }
    } finally { Pop-Location }
}

function Get-Codes([string]$keys) {
    $out = & (Join-Path $ime "target\debug\tsfhost.exe") --tip $TipName --input send --wait 0 --gap 25 --keys $keys --then none 2>&1
    # The result line ends with the UTF-16 code points ("<label>: 4F60 597D"); the label may
    # be mojibake in the console, so we only trust the trailing hex run.
    $line = $out | Where-Object { $_ -match "([0-9A-F]{4}\s*)+$" } | Select-Object -Last 1
    if (-not $line) { return "" }
    ($line -replace "^.*:\s*", "").Trim()
}

function Check([string]$name, [string]$keys, [string]$expect) {
    # The host aborts its own typing when another window grabs the foreground (the user is
    # working on the machine, a tray popup opens, ...). That is not a product failure, so
    # retry a couple of times before calling it FAIL.
    $got = ""
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        $got = Get-Codes $keys
        if ($got -eq $expect) { break }
        Start-Sleep -Milliseconds 250
    }
    if ($got -eq $expect) {
        Write-Host ("  OK   {0,-18} {1}" -f $name, $got) -ForegroundColor Green
    } else {
        Write-Host ("  FAIL {0,-18} keys={1} expect={2} got={3}" -f $name, $keys, $expect, $got) -ForegroundColor Red
        $script:failed++
    }
}

Write-Host "== tsfhost (real TSF chain, typed right after activation) ==" -ForegroundColor Cyan
# Warm up once: the first run may start the server / deploy the engine.
& (Join-Path $ime "target\debug\tsfhost.exe") --tip $TipName --input send --gap 20 --keys "a" --then esc | Out-Null

Check "chinese-word"   "nihao "        "4F60 597D"                 # ni hao <space> -> NiHao
Check "punctuation"    "ni."           "4F60 3002"                 # ni . -> candidate + Chinese full stop
Check "ip-address"     "192.168.1.1"   "0031 0039 0032 002E 0031 0036 0038 002E 0031 002E 0031"
Check "decimal"        "3.14"          "0033 002E 0031 0034"
Check "time-colon"     "12:30"         "0031 0032 003A 0033 0030"
Check "backspace-all"  "nihao <<<"     ""                          # committed word then 3 backspaces
Check "ip-backspace"   "192.168.1.1<<<<<<<<<<<" ""

if ($failed -eq 0) {
    Write-Host "ALL PASS" -ForegroundColor Green
    exit 0
} else {
    Write-Host ("FAILED: {0} check(s)" -f $failed) -ForegroundColor Red
    exit 1
}
