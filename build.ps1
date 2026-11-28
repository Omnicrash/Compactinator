# Builds Compactinator with the native Windows Rust toolchain.
param([string]$Cmd = 'build', [switch]$Release)
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
Set-Location $PSScriptRoot
$args2 = @($Cmd)
if ($Release) { $args2 += '--release' }
& cargo @args2 2>&1 | ForEach-Object { "$_" }
"EXIT $LASTEXITCODE"
