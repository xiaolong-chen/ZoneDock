$ErrorActionPreference = 'Stop'

$RepoRoot = Split-Path -Parent $PSScriptRoot
$ToolchainRoot = $RepoRoot
$RustBase = Join-Path $RepoRoot '_toolchain\rust'
if (-not (Test-Path (Join-Path $RustBase 'cargo\bin\cargo.exe'))) {
    $ParentRoot = Split-Path -Parent $RepoRoot
    $ParentRustBase = Join-Path $ParentRoot '_toolchain\rust'
    if (Test-Path (Join-Path $ParentRustBase 'cargo\bin\cargo.exe')) {
        $ToolchainRoot = $ParentRoot
        $RustBase = $ParentRustBase
    }
}
$CargoBin = Join-Path $RustBase 'cargo\bin'
$PortableCargo = Join-Path $CargoBin 'cargo.exe'
$UsePortable = Test-Path $PortableCargo

if ($UsePortable) {
    $TmpDir = Join-Path $ToolchainRoot '_toolchain\tmp'
    if (-not (Test-Path $TmpDir)) {
        New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null
    }
    $env:RUSTUP_HOME = Join-Path $RustBase 'rustup'
    $env:CARGO_HOME  = Join-Path $RustBase 'cargo'
    $env:TEMP        = $TmpDir
    $env:TMP         = $TmpDir
    if (-not ($env:PATH -split ';' | Where-Object { $_ -eq $CargoBin })) {
        $env:PATH = "$CargoBin;$env:PATH"
    }
    $CargoExe = $PortableCargo
} else {
    $cargoCmd = Get-Command cargo.exe -ErrorAction SilentlyContinue
    if ($null -eq $cargoCmd) {
        throw "cargo.exe not found: install Rust (MSVC) or place a portable toolchain in _toolchain\rust."
    }
    $CargoExe = $cargoCmd.Source
}

$hasLink = $null -ne (Get-Command link.exe -ErrorAction SilentlyContinue)
if (-not $hasLink -or [string]::IsNullOrEmpty($env:LIB)) {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    $installPath = $null
    if (Test-Path $vswhere) {
        $installPath = & $vswhere -latest -products "*" -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    }
    $vcvars = if ($installPath) { Join-Path $installPath 'VC\Auxiliary\Build\vcvars64.bat' } else { $null }
    if ($vcvars -and (Test-Path $vcvars)) {
        $lines = cmd.exe /c "`"$vcvars`" >nul && set"
        foreach ($line in $lines) {
            $eq = $line.IndexOf('=')
            if ($eq -gt 0) {
                $name  = $line.Substring(0, $eq)
                $value = $line.Substring($eq + 1)
                Set-Item -Path "Env:$name" -Value $value
            }
        }
        if ($UsePortable) {
            $env:RUSTUP_HOME = Join-Path $RustBase 'rustup'
            $env:CARGO_HOME  = Join-Path $RustBase 'cargo'
            if (-not ($env:PATH -split ';' | Where-Object { $_ -eq $CargoBin })) {
                $env:PATH = "$CargoBin;$env:PATH"
            }
        }
    } else {
        Write-Warning "vcvars64.bat not found via vswhere ($vswhere); link.exe may fail. Install VS Build Tools with the Desktop development with C++ workload."
    }
}

& $CargoExe @args
$code = $LASTEXITCODE
if ($MyInvocation.InvocationName -ne '.') {
    exit $code
}
