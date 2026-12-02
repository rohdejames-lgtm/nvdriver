<#
.SYNOPSIS
  Builds v100bar0.sys (kernel helper, test-signed), v100-unlock.exe and
  RunV100.exe (one-click front end with the signed helper embedded) into windows\out.

.DESCRIPTION
  Needs: Visual Studio 2022 Build Tools (MSVC), the Windows Driver Kit (WDK)
  kernel headers/libs, signtool from the Windows SDK, and Rust (rustup on PATH,
  or the private toolchain setup-rust.ps1 installs under .toolchains\rust).
  The WDK and SDK are found under "Windows Kits\10" unless -WdkRoot/-SdkInclude
  point elsewhere.
  Nothing is installed or loaded. Signing creates (once) a self-signed
  code-signing certificate "CN=V100Bar0 Local Test Signing" in the current
  user's personal store; it is only usable with Windows test signing on.
#>
param(
    [string]$Out = (Join-Path $PSScriptRoot 'out'),
    [string]$WdkRoot = (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10'),
    [string]$WdkVersion = '',
    [string]$SdkInclude = '',
    [string]$RustRoot = (Join-Path $PSScriptRoot '.toolchains\rust'),
    [switch]$SkipRust,
    [switch]$SkipSign
)
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force -Path $Out | Out-Null

function Run([string]$exe, [string[]]$arguments) {
    & $exe @arguments
    if ($LASTEXITCODE -ne 0) { throw "$([IO.Path]::GetFileName($exe)) failed with exit code $LASTEXITCODE" }
}

# ---- MSVC -------------------------------------------------------------------
$vsRoots = @(
    'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools',
    'C:\Program Files\Microsoft Visual Studio\2022\BuildTools',
    'C:\Program Files\Microsoft Visual Studio\2022\Community',
    'C:\Program Files\Microsoft Visual Studio\2022\Professional',
    'C:\Program Files\Microsoft Visual Studio\2022\Enterprise'
)
$msvc = $vsRoots | Where-Object { Test-Path "$_\VC\Tools\MSVC" } |
    ForEach-Object { Get-ChildItem "$_\VC\Tools\MSVC" -Directory } |
    Sort-Object Name -Descending | Select-Object -First 1
if (-not $msvc) { throw 'MSVC (Visual Studio 2022 Build Tools) not found' }
$msvcBin = Join-Path $msvc.FullName 'bin\Hostx64\x64'
$cl = Join-Path $msvcBin 'cl.exe'
$link = Join-Path $msvcBin 'link.exe'

# ---- WDK --------------------------------------------------------------------
if (-not $WdkVersion) {
    $WdkVersion = Get-ChildItem (Join-Path $WdkRoot 'Include') -Directory -ErrorAction SilentlyContinue |
        Where-Object { Test-Path (Join-Path $_.FullName 'km\ntifs.h') } |
        Sort-Object Name -Descending | Select-Object -First 1 -ExpandProperty Name
    if (-not $WdkVersion) { throw "No WDK kernel headers (km\ntifs.h) under $WdkRoot\Include: install the WDK or pass -WdkRoot" }
}
if (-not $SdkInclude) { $SdkInclude = Join-Path (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Include') $WdkVersion }
$inc = Join-Path $WdkRoot "Include\$WdkVersion"
$klib = Join-Path $WdkRoot "Lib\$WdkVersion\km\x64"
foreach ($p in "$inc\km\ntifs.h", "$inc\km\crt", "$inc\shared", "$SdkInclude\shared\specstrings.h", "$klib\ntoskrnl.lib", "$klib\BufferOverflowFastFailK.lib") {
    if (-not (Test-Path $p)) { throw "WDK file missing: $p" }
}
$signtool = Get-ChildItem 'C:\Program Files (x86)\Windows Kits\10\bin' -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match '\\x64\\' } | Sort-Object FullName -Descending | Select-Object -First 1

# ---- v100bar0.sys -------------------------------------------------------------
$src = Join-Path $PSScriptRoot 'v100bar0'
$obj = Join-Path $Out 'v100bar0.obj'
$sys = Join-Path $Out 'v100bar0.sys'
Write-Host "Compiling v100bar0.sys with $($msvc.Name)"
Run $cl @('/nologo', '/c', '/kernel', '/W4', '/WX', '/O2', '/GS', '/Gy', '/Zi', '/Zc:wchar_t',
    '/D_AMD64_', '/DAMD64', '/D_WIN64', '/DPOOL_NX_OPTIN=1',
    "/I$inc\km\crt", "/I$inc\km", "/I$inc\shared", "/I$SdkInclude\shared", "/I$src",
    "/Fo$obj", "/Fd$(Join-Path $Out 'v100bar0_c.pdb')", (Join-Path $src 'v100bar0.c'))
Run $link @('/nologo', '/DRIVER', '/SUBSYSTEM:NATIVE,10.00', '/ENTRY:GsDriverEntry', '/NODEFAULTLIB',
    '/RELEASE', '/DEBUG', '/OPT:REF', '/OPT:ICF', '/MACHINE:X64', '/NXCOMPAT', '/DYNAMICBASE',
    "/OUT:$sys", "/PDB:$(Join-Path $Out 'v100bar0.pdb')", $obj,
    (Join-Path $klib 'ntoskrnl.lib'), (Join-Path $klib 'BufferOverflowFastFailK.lib'))

if (-not $SkipSign) {
    if (-not $signtool) { throw 'signtool.exe not found under Windows Kits\10\bin' }
    $subject = 'CN=V100Bar0 Local Test Signing'
    $cert = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert | Where-Object Subject -eq $subject |
        Sort-Object NotAfter -Descending | Select-Object -First 1
    if (-not $cert) {
        Write-Host "Creating self-signed test certificate $subject"
        $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $subject `
            -CertStoreLocation Cert:\CurrentUser\My -KeyAlgorithm RSA -KeyLength 3072 `
            -HashAlgorithm SHA256 -NotAfter (Get-Date).AddYears(5)
    }
    Run $signtool.FullName @('sign', '/fd', 'SHA256', '/sha1', $cert.Thumbprint, '/s', 'My', $sys)
}

# ---- v100-unlock.exe ----------------------------------------------------------
if (-not $SkipRust) {
    $private = Join-Path $RustRoot 'cargo\bin\cargo.exe'
    if (Test-Path $private) {
        $env:RUSTUP_HOME = Join-Path $RustRoot 'rustup'
        $env:CARGO_HOME = Join-Path $RustRoot 'cargo'
        $env:PATH = (Join-Path $env:CARGO_HOME 'bin') + ';' + $env:PATH
        $cargo = $private
    } else {
        $cargo = (Get-Command cargo.exe -ErrorAction SilentlyContinue).Source
        if (-not $cargo) { throw 'Rust not found: install rustup, or run setup-rust.ps1' }
    }
    $crate = Join-Path $PSScriptRoot 'v100-unlock'
    $env:CARGO_TARGET_DIR = Join-Path $Out 'cargo-target'
    # RunV100.exe embeds the helper; build.rs reads it from here.
    $env:V100BAR0_SYS = $sys
    Push-Location $crate
    try {
        Run $cargo @('build', '--release', '--locked')
        Run $cargo @('test', '--release', '--locked')
    } finally { Pop-Location }
    foreach ($e in 'v100-unlock.exe', 'RunV100.exe') {
        Copy-Item (Join-Path $env:CARGO_TARGET_DIR "release\$e") $Out -Force
    }
}

Get-ChildItem $Out -File | Where-Object { $_.Extension -in '.sys', '.exe' } |
    ForEach-Object { '{0}  {1}  {2} bytes' -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash, $_.Name, $_.Length }
