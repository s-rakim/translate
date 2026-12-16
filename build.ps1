# Builds Live Translate: target\release\LiveTranslate.exe
# Needs Rust (https://rustup.rs) and Node.js (for the TypeScript compiler).
param([switch]$Debug, [switch]$Test)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (-not (Get-Command cargo -ErrorAction SilentlyContinue) -and (Test-Path $cargoBin)) {
    $env:PATH = "$cargoBin;$env:PATH"
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { throw 'Rust is not installed: get it from https://rustup.rs' }
if (-not (Get-Command node -ErrorAction SilentlyContinue)) { throw 'Node.js is not installed: get it from https://nodejs.org' }

# The windows-gnu Rust toolchain needs a dlltool that works without an
# assembler. LLVM's does: it is llvm-ar.exe (rustup component llvm-tools)
# run under the name dlltool.exe.
$host_ = (rustc -vV | Select-String '^host: (.+)$').Matches[0].Groups[1].Value
if ($host_ -like '*windows-gnu*') {
    $sysroot = (rustc --print sysroot).Trim()
    $bin = Join-Path $sysroot "lib\rustlib\$host_\bin"
    $tools = Join-Path $env:USERPROFILE '.cargo\gnu-tools'
    $dlltool = Join-Path $tools 'dlltool.exe'
    if (-not (Test-Path $dlltool)) {
        $llvmAr = Join-Path $bin 'llvm-ar.exe'
        if (-not (Test-Path $llvmAr)) {
            Write-Host 'Adding the llvm-tools component (needed once for the GNU toolchain)...'
            rustup component add llvm-tools
        }
        New-Item -ItemType Directory -Force $tools | Out-Null
        Copy-Item $llvmAr $dlltool
    }
    $env:PATH = "$tools;$env:PATH"
    # .cargo\config.toml links with rust-lld (see the note there); give cargo
    # its full path so it never depends on how the name is looked up.
    $lld = Join-Path $bin 'rust-lld.exe'
    if (Test-Path $lld) { $env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER = $lld }
}

if (-not (Test-Path 'node_modules\typescript')) { npm install }

if ($Test) { cargo test; exit $LASTEXITCODE }
if ($Debug) { cargo build } else { cargo build --release }
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$exe = if ($Debug) { 'target\debug\LiveTranslate.exe' } else { 'target\release\LiveTranslate.exe' }
Write-Host "Built $exe"
