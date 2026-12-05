param(
    [Parameter(Mandatory)][string]$OutDirectory
)
$ErrorActionPreference = 'Stop'
$root = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
$fai = Join-Path $root 'rust\target\release\fai.exe'
if (-not (Test-Path -LiteralPath $fai -PathType Leaf)) {
    throw 'Build the Windows x64 MSVC release binaries before packaging.'
}
& $fai pack-windows --out $OutDirectory
exit $LASTEXITCODE
